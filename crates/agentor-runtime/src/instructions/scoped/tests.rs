use std::{
    fs,
    sync::{Arc, Mutex},
};

use agentor_core::{
    DeletionPolicy, PermissionMode, PermissionPolicy, SessionError, WorkspaceTrust,
};
use agentor_model::{
    AssistantMessage, CancellationToken, FinishReason, Message, ModelEvent, ModelProvider,
    ModelRequest, ModelResponse, ModelStream,
};
use futures_util::stream;
use serde_json::{Value, json};

use crate::{bootstrap_configured, execution::Execution, tools::Dispatcher};

#[derive(Default)]
struct Model {
    requests: Mutex<Vec<ModelRequest>>,
}

impl ModelProvider for Model {
    fn stream(&self, request: ModelRequest, _: CancellationToken) -> ModelStream {
        let mut requests = self.requests.lock().unwrap();
        let calls = if requests.is_empty() {
            serde_json::from_value(json!([
                {"id":"directory", "name":"read", "arguments":{"path":"module"}},
                {"id":"file", "name":"read", "arguments":{"path":"module/sub/lib.rs"}},
                {"id":"batch", "name":"read_batch", "arguments":{
                    "paths":["module/sub/lib.rs", "other/lib.rs", "unread/missing.rs", ".agentor/local/private.rs"]
                }},
                {"id":"glob", "name":"glob", "arguments":{"pattern":"**/glob.txt"}},
                {"id":"grep", "name":"grep", "arguments":{"pattern":"needle", "include":"**/*.txt"}},
                {"id":"paths", "name":"grep", "arguments":{"pattern":["alpha","beta"],"include":"**/*.log","mode":"files","limit":1}},
                {"id":"counts", "name":"grep", "arguments":{"pattern":"gamma","include":"**/*.log","mode":"count"}},
                {"id":"empty", "name":"grep", "arguments":{"pattern":"no match", "directory":"empty/sub"}},
                {"id":"failed", "name":"glob", "arguments":{"pattern":"[", "directory":"failed"}},
                {"id":"private", "name":"glob", "arguments":{"pattern":"**/*", "directory":".agentor/local"}}
            ]))
            .unwrap()
        } else {
            Vec::new()
        };
        requests.push(request);
        let finish_reason = if calls.is_empty() {
            FinishReason::Stop
        } else {
            FinishReason::ToolCalls
        };
        Box::pin(stream::iter([Ok(ModelEvent::Completed(ModelResponse {
            message: AssistantMessage {
                content: None,
                tool_calls: calls,
                continuation: None,
            },
            finish_reason,
            usage: None,
        }))]))
    }
}

#[tokio::test]
async fn scoped_instructions_follow_successful_reads_and_searches_and_stay_out_of_history() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    for (path, text) in [
        ("AGENTS.md", "root fixture"),
        ("module/AGENTS.md", "module fixture"),
        (
            "module/.claude/CLAUDE.md",
            "module Claude fixture @../shared.md",
        ),
        ("module/shared.md", "shared Claude fixture"),
        (
            "module/sub/CLAUDE.local.md",
            "submodule Claude local fixture",
        ),
        ("unread/CLAUDE.md", "unread Claude fixture"),
        ("module/sub/AGENTS.md", "submodule fixture"),
        ("module/sub/lib.rs", "module source"),
        ("other/AGENTS.md", "other fixture"),
        ("other/lib.rs", "other source"),
        ("unread/AGENTS.md", "unread fixture"),
        (".agentor/local/AGENTS.md", "private fixture"),
        (".agentor/local/private.rs", "private source"),
        (".gitignore", "/ignored/"),
        ("glob/AGENTS.md", "glob parent fixture"),
        ("glob/child/AGENTS.md", "glob child fixture"),
        ("glob/child/glob.txt", "glob source"),
        ("grep/AGENTS.md", "grep fixture"),
        ("grep/source.txt", "needle first\nneedle second"),
        ("alpha/source.log", "alpha"),
        ("alpha/AGENTS.md", "paths fixture"),
        ("beta/source.log", "beta"),
        ("beta/AGENTS.md", "off-page fixture"),
        ("gamma/source.log", "gamma\ngamma"),
        ("gamma/AGENTS.md", "counts fixture"),
        ("empty/sub/AGENTS.md", "empty search fixture"),
        ("failed/AGENTS.md", "failed search fixture"),
        ("ignored/AGENTS.md", "ignored search fixture"),
        ("ignored/glob.txt", "needle ignored"),
        ("unmatched/AGENTS.md", "unmatched search fixture"),
        ("unmatched/source.txt", "other text"),
    ] {
        let path = root.join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }
    let config_path = root.join("config.toml");
    let cancellation = CancellationToken::new();
    for (trust, enabled, over_budget) in [
        (WorkspaceTrust::Trusted, true, false),
        (WorkspaceTrust::Trusted, false, false),
        (WorkspaceTrust::Untrusted, true, false),
        (WorkspaceTrust::Undecided, true, false),
        (WorkspaceTrust::Trusted, true, true),
    ] {
        fs::write(
            &config_path,
            format!(
                r#"
[defaults]
model = "fixture/model"
[providers.fixture]
type = "openai-compatible"
base_url = "http://localhost/v1"
api_key = "fixture"
[providers.fixture.models.model]
id = "test"
context_window = 32000
[prompts]
agents_md = {enabled}
claude_md = {enabled}
"#
            ),
        )
        .unwrap();
        let config = agentor_config::Config::load(&config_path).unwrap();
        let policy = PermissionPolicy::new(PermissionMode::ReadOnly, DeletionPolicy::Deny, trust);
        let project = Arc::new(
            crate::instructions::WorkspaceInstructions::load(
                &config,
                root,
                root,
                None,
                Some(&config_path),
            )
            .unwrap(),
        );
        let setup = bootstrap_configured(root, &config, None, policy, None, &project).unwrap();
        let mut session = setup.session;
        let mut dispatcher = Dispatcher::new(&setup.workspace, policy);
        let model = Model::default();
        session.start_turn("Inspect modules".into()).unwrap();
        if over_budget {
            // Long single-character runs still cost about one token per eight
            // bytes; the file must exceed the window after that compression.
            fs::write(root.join("grep/AGENTS.md"), "x".repeat(250_000)).unwrap();
        }
        let result = Execution::default()
            .advance(
                &mut session,
                &model,
                &mut dispatcher,
                Default::default(),
                &cancellation,
                &|_| {},
            )
            .await;
        if over_budget {
            assert!(matches!(result, Err(SessionError::Context(_))));
            assert_eq!(model.requests.lock().unwrap().len(), 1);
            continue;
        }
        assert!(matches!(
            result.unwrap(),
            agentor_core::TurnOutcome::Finished(_)
        ));
        let history = session.history().unwrap();
        let serialized = serde_json::to_string(history).unwrap();
        assert!(!serialized.contains("shared Claude fixture"));
        assert!(!serialized.contains("module fixture"));
        assert!(serialized.contains("module source"));
        assert!(!serialized.contains("glob child fixture"));
        assert!(!serialized.contains("grep fixture"));
        let result = |id| {
            history
                .iter()
                .find_map(|message| match message {
                    Message::Tool(result) if result.tool_call_id == id => {
                        Some(serde_json::from_str::<Value>(&result.content).unwrap())
                    }
                    _ => None,
                })
                .unwrap()
        };
        let glob_path = std::path::PathBuf::from("glob")
            .join("child")
            .join("glob.txt");
        assert_eq!(
            result("glob"),
            json!({"paths":[glob_path.to_str().unwrap()], "truncated":false})
        );
        let grep = result("grep");
        assert_eq!(grep["lines"].as_array().unwrap().len(), 2);
        assert_eq!(grep["lines"][0]["text"], "needle first");
        assert_eq!(grep["lines"][1]["text"], "needle second");
        assert_eq!(result("paths")["next_offset"], 1);
        assert_eq!(result("counts")["counts"][0]["count"], 2);
        assert_eq!(result("empty"), json!({"lines":[], "truncated":false}));
        assert!(result("failed")["error"].is_string());
        assert!(
            result("private")["paths"]
                .as_array()
                .unwrap()
                .iter()
                .any(|path| {
                    path.as_str()
                        .is_some_and(|path| path.ends_with("private.rs"))
                })
        );

        session.start_turn("New question".into()).unwrap();
        Execution::default()
            .advance(
                &mut session,
                &model,
                &mut dispatcher,
                Default::default(),
                &cancellation,
                &|_| {},
            )
            .await
            .unwrap();
        let requests = model.requests.lock().unwrap();
        assert_eq!(requests.len(), 3);
        let initial = requests[0].instructions.as_deref().unwrap();
        let after_tools = requests[1].instructions.as_deref().unwrap();
        // The rules stay attached: the next turn keeps the same request prefix.
        assert_eq!(requests[2].instructions.as_deref(), Some(after_tools));
        assert!(!initial.contains("module Claude fixture"));
        assert!(!initial.contains("module fixture"));
        assert_eq!(initial.contains("root fixture"), enabled);
        if enabled && trust == WorkspaceTrust::Trusted {
            for text in [
                "root fixture",
                "\nmodule fixture\n",
                "submodule fixture",
                "other fixture",
                "module Claude fixture",
                "shared Claude fixture",
                "submodule Claude local fixture",
                "glob parent fixture",
                "glob child fixture",
                "grep fixture",
                "paths fixture",
                "counts fixture",
                "empty search fixture",
            ] {
                assert_eq!(after_tools.matches(text).count(), 1, "{text}");
            }
            let scope = std::path::Path::new("module").join(".claude/CLAUDE.md");
            assert!(after_tools.contains(&format!(
                "{} (apply only within module and its descendants)",
                scope.display()
            )));
            assert!(after_tools.find("\nmodule fixture") < after_tools.find("\nsubmodule fixture"));
            assert!(
                after_tools.find("glob parent fixture") < after_tools.find("glob child fixture")
            );
            for text in [
                "unread fixture",
                "unread Claude fixture",
                "off-page fixture",
                "private fixture",
                "failed search fixture",
                "ignored search fixture",
                "unmatched search fixture",
            ] {
                assert!(!after_tools.contains(text), "{text}");
            }
        } else {
            assert_eq!(after_tools, initial);
        }
    }
}
