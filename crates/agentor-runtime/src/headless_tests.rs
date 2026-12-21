use std::{collections::VecDeque, fs, sync::Mutex};

use crate::journal::{ExistingJournal, QuestionCheckpoint};
use agentor_model::{
    AssistantMessage, FinishReason, Message, ModelError, ModelEvent, ModelRequest, ModelResponse,
    ModelStream, ToolCall,
};
use agentor_protocol::{Question, QuestionAnswer, QuestionId};
use agentor_storage::{SessionId, SessionPayload, SessionStore};
use agentor_workspace::WorkspaceRoot;
use futures_util::stream;
use serde_json::{Value, json};

use super::*;

struct FakeModel {
    responses: Mutex<VecDeque<Vec<Result<ModelEvent, ModelError>>>>,
    requests: Mutex<Vec<ModelRequest>>,
    on_first_request: Mutex<Option<Box<dyn FnOnce() + Send>>>,
}

impl FakeModel {
    fn new(responses: Vec<Vec<Result<ModelEvent, ModelError>>>) -> Self {
        Self {
            responses: Mutex::new(responses.into()),
            requests: Mutex::new(Vec::new()),
            on_first_request: Mutex::new(None),
        }
    }

    fn on_first_request(mut self, action: impl FnOnce() + Send + 'static) -> Self {
        *self.on_first_request.get_mut().unwrap() = Some(Box::new(action));
        self
    }
}

impl ModelProvider for FakeModel {
    fn stream(&self, request: ModelRequest, _: CancellationToken) -> ModelStream {
        self.requests.lock().unwrap().push(request);
        let action = self.on_first_request.lock().unwrap().take();
        if let Some(action) = action {
            action();
        }
        Box::pin(stream::iter(
            self.responses.lock().unwrap().pop_front().unwrap(),
        ))
    }
}

fn call(id: &str, name: &str, arguments: Value) -> ToolCall {
    ToolCall {
        id: id.into(),
        name: name.into(),
        arguments: serde_json::from_value(arguments).unwrap(),
    }
}

fn response(text: &str, finish_reason: FinishReason, tool_calls: Vec<ToolCall>) -> ModelEvent {
    ModelEvent::Completed(ModelResponse {
        message: AssistantMessage {
            content: Some(text.into()),
            tool_calls,
        },
        finish_reason,
        usage: None,
    })
}

#[tokio::test]
async fn skills_are_discovered_before_activation_and_nested_skills_follow_file_access() {
    let project = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    for (root, path, text) in [
        (
            home.path(),
            ".claude/skills/global-skill/SKILL.md",
            "---\nname: global-skill\ndescription: global fixture summary\n---\nGLOBAL BODY",
        ),
        (
            project.path(),
            ".agents/skills/project-skill/SKILL.md",
            "---\nname: project-skill\ndescription: project fixture summary\n---\nPROJECT BODY",
        ),
        (
            project.path(),
            ".claude/skills/manual/SKILL.md",
            "---\ndescription: manual fixture summary\ndisable-model-invocation: true\n---\nMANUAL BODY",
        ),
        (
            project.path(),
            "src/.claude/skills/nested/SKILL.md",
            "---\ndescription: nested fixture summary\npaths: ['*.rs']\n---\nNESTED BODY",
        ),
        (project.path(), "src/lib.rs", "// fixture"),
    ] {
        let file = root.join(path);
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(file, text).unwrap();
    }
    let workspace = Workspace::new(project.path()).unwrap();
    let provider = FakeModel::new(vec![
        vec![Ok(response(
            "",
            FinishReason::ToolCalls,
            vec![call("scan", "read", json!({"path":"src/lib.rs"}))],
        ))],
        vec![Ok(response(
            "",
            FinishReason::ToolCalls,
            vec![
                call(
                    "activate",
                    "skill_read",
                    json!({"id":"project-skill", "path":"SKILL.md", "arguments":""}),
                ),
                call(
                    "activate-relative",
                    "skill_read",
                    json!({"id":"project-skill", "path":"./SKILL.md", "arguments":""}),
                ),
                call(
                    "blocked",
                    "skill_read",
                    json!({"id":"manual", "path":"SKILL.md", "arguments":""}),
                ),
            ],
        ))],
        vec![Ok(response("Done", FinishReason::Stop, vec![]))],
    ]);
    let outcome = execute(
        fixture_session(),
        &provider,
        (&workspace, Some(home.path().to_owned())),
        OneShot::Send {
            images: vec![],
            prompt: "Inspect".into(),
            journal: None,
        },
        &CancellationToken::new(),
        |_| Ok(()),
    )
    .await
    .unwrap();
    assert!(matches!(outcome, Outcome::Completed { .. }));
    let requests = provider.requests.lock().unwrap();
    let first = requests[0].instructions.as_deref().unwrap();
    assert!(first.contains("global fixture summary") && first.contains("project fixture summary"));
    assert!(
        !first.contains("BODY")
            && !first.contains("manual fixture")
            && !first.contains("nested fixture")
    );
    assert!(
        requests[0]
            .tools
            .iter()
            .any(|tool| tool.name == "skill_read")
    );
    assert!(
        requests[1]
            .instructions
            .as_deref()
            .unwrap()
            .contains("nested fixture summary")
    );
    let tool_data: Vec<Value> = requests[2]
        .messages
        .iter()
        .filter_map(|message| match message {
            Message::Tool(result) if result.tool_call_id != "scan" => {
                serde_json::from_str(&result.content).ok()
            }
            _ => None,
        })
        .collect();
    assert_eq!(tool_data[0]["text"], "PROJECT BODY");
    assert!(tool_data[0]["argument_adjustments"].is_array());
    assert_eq!(tool_data[1]["text"], "PROJECT BODY");
    assert!(tool_data[2]["error"].is_string());
}

async fn inspect(provider: &FakeModel) -> (Vec<Value>, Outcome) {
    inspect_lines(provider, "notes").await
}

async fn inspect_lines(provider: &FakeModel, notes: &str) -> (Vec<Value>, Outcome) {
    let directory = tempfile::tempdir().unwrap();
    std::fs::write(directory.path().join("notes.txt"), notes).unwrap();
    let workspace = Workspace::new(directory.path()).unwrap();
    let mut records = Vec::new();
    let outcome = execute(
        fixture_session(),
        provider,
        (&workspace, None),
        OneShot::Send {
            images: vec![],
            prompt: "Inspect".into(),
            journal: None,
        },
        &CancellationToken::new(),
        |event| {
            records.push(serde_json::to_value(event).unwrap());
            Ok(())
        },
    )
    .await
    .unwrap();
    (records, outcome)
}

fn fixture_session() -> Session {
    let mut session = Session::new("fake".into(), "inspect".into(), Vec::new());
    tools::configure_catalog(
        &mut session,
        tools::read_only_policy(),
        agentor_config::EditFormat::Exact,
    )
    .unwrap();
    session
}

#[tokio::test]
async fn tool_discovery_guidance_tracks_the_installed_catalog() {
    let provider = FakeModel::new(
        (0..3)
            .map(|_| vec![Ok(response("Done", FinishReason::Stop, vec![]))])
            .collect(),
    );
    let directory = tempfile::tempdir().unwrap();
    let workspace = Workspace::new(directory.path()).unwrap();
    let mut session = fixture_session();
    let policy = tools::read_only_policy().with_workspace_trust(crate::WorkspaceTrust::Trusted);
    let mut dispatcher = tools::Dispatcher::new(&workspace, policy);
    for mode in [
        crate::PermissionMode::ReadOnly,
        crate::PermissionMode::ReadWrite,
        crate::PermissionMode::ReadOnly,
    ] {
        dispatcher.set_permission_mode(&mut session, mode).unwrap();
        session.start_turn("Inspect".into()).unwrap();
        session
            .step(&provider, CancellationToken::new(), |_| Ok(()))
            .await
            .unwrap();
    }
    let requests = provider.requests.lock().unwrap();
    for (request, can_edit) in requests.iter().zip([false, true, false]) {
        let search = request
            .tools
            .iter()
            .find(|tool| tool.name == "tool_search")
            .unwrap();
        let guidance = search.description.as_deref().unwrap();
        assert_eq!(guidance.contains("load apply_patch"), can_edit);
        assert_eq!(guidance.contains("load exec"), can_edit);
        assert_eq!(
            request.tools.iter().any(|tool| tool.name == "shell"),
            can_edit
        );
        assert!(!request.tools.iter().any(|tool| tool.name == "exec"));
        let status = request
            .tools
            .iter()
            .find(|tool| tool.name == "git_status")
            .unwrap();
        assert_eq!(status.parameters["properties"]["offset"]["minimum"], 0);
        assert_eq!(status.parameters["properties"]["bytes"]["maximum"], 65536);
        assert!(
            status
                .parameters
                .get("required")
                .is_none_or(|required| required == &json!([]))
        );
        assert_eq!(status.parameters["additionalProperties"], json!(false));
        assert!(!guidance.contains("load semantic_search"));
        assert!(!guidance.contains("load agent_start"));
        assert!(!request.tools.iter().any(|tool| tool.name == "apply_patch"));
    }
}

#[tokio::test]
async fn tool_search_loads_the_selected_schema_in_the_next_request() {
    let provider = FakeModel::new(vec![
        vec![Ok(response(
            "",
            FinishReason::ToolCalls,
            vec![
                call("list", "tool_list", json!({})),
                call("find", "tool_search", json!({"query":"artifact_write"})),
                call(
                    "find-more",
                    "tool_search",
                    json!({"names":["artifact_list","skills_list"],"query":" "}),
                ),
            ],
        ))],
        vec![Ok(response(
            "",
            FinishReason::ToolCalls,
            vec![call(
                "write",
                "artifact_write",
                json!({"id":"result","text":"content"}),
            )],
        ))],
        vec![Ok(response("Done", FinishReason::Stop, vec![]))],
    ]);
    let (_, outcome) = inspect(&provider).await;
    assert!(matches!(outcome, Outcome::Completed { .. }));
    assert_eq!(outcome.artifacts()[0].id, "result");
    assert_eq!(outcome.artifacts()[0].text, "content");
    let requests = provider.requests.lock().unwrap();
    assert!(
        !requests[0]
            .tools
            .iter()
            .any(|tool| tool.name == "artifact_write")
    );
    assert!(
        requests[1]
            .tools
            .iter()
            .any(|tool| tool.name == "artifact_write")
    );
    assert!(
        !requests[1]
            .tools
            .iter()
            .any(|tool| tool.name == "artifact_read")
    );
    for request in &requests[1..] {
        for name in ["artifact_write", "artifact_list", "skills_list"] {
            assert!(request.tools.iter().any(|tool| tool.name == name), "{name}");
        }
    }
}

#[tokio::test]
async fn independent_reads_start_as_one_batch_and_return_in_call_order() {
    let provider = FakeModel::new(vec![
        vec![Ok(response(
            "",
            FinishReason::ToolCalls,
            vec![
                call("first", "read", json!({"path":"notes.txt"})),
                call("second", "glob", json!({"pattern":"*.txt"})),
            ],
        ))],
        vec![Ok(response("Done", FinishReason::Stop, vec![]))],
    ]);
    let (events, outcome) = inspect(&provider).await;
    assert!(matches!(outcome, Outcome::Completed { .. }));
    let kinds = events
        .iter()
        .take(4)
        .map(|event| event["type"].as_str().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(
        kinds,
        [
            "tool_started",
            "tool_started",
            "tool_finished",
            "tool_finished"
        ]
    );
    let requests = provider.requests.lock().unwrap();
    let ids = requests[1]
        .messages
        .iter()
        .filter_map(|message| match message {
            Message::Tool(result) => Some(result.tool_call_id.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(ids, ["first", "second"]);
}

async fn execute_with_journal(
    workspace: &Workspace,
    journal: &mut Journal,
    provider: &FakeModel,
    prompt: &str,
) -> Outcome {
    execute(
        fixture_session(),
        provider,
        (workspace, None),
        OneShot::Send {
            images: vec![],
            prompt: prompt.into(),
            journal: Some(journal),
        },
        &CancellationToken::new(),
        |_| Ok(()),
    )
    .await
    .unwrap()
}

fn assert_prompt_saved(previous: Option<&SessionPayload>, saved: &SessionPayload, prompt: &str) {
    let mut expected = previous.map_or_else(
        || json!([]),
        |p| serde_json::from_slice::<Value>(&p.bytes).unwrap()["messages"].take(),
    );
    expected
        .as_array_mut()
        .unwrap()
        .push(json!({"role":"user", "content":prompt}));
    let snapshot: Value = serde_json::from_slice(&saved.bytes).unwrap();
    assert_eq!(snapshot["messages"], expected);
    assert!(snapshot["question"].is_null());
}

#[tokio::test]
async fn tool_batch_is_saved_before_a_failing_next_model_request() {
    let mut fixture = ResumeFixture::new();
    let provider = FakeModel::new(vec![
        vec![Ok(response(
            "",
            FinishReason::ToolCalls,
            vec![
                call("first", "read", json!({"path":"notes.txt"})),
                call("second", "glob", json!({"pattern":"*.txt"})),
            ],
        ))],
        vec![Err(ModelError::Network)],
    ]);
    let outcome = execute_with_journal(
        &fixture.workspace,
        &mut fixture.journal,
        &provider,
        "Inspect",
    )
    .await;
    assert!(matches!(
        outcome,
        Outcome::Failed {
            error: FailureCode::Model,
            ..
        }
    ));
    assert_eq!(provider.requests.lock().unwrap().len(), 2);

    let mut restored = fixture_session();
    assert!(fixture.journal.restore(&mut restored).unwrap().is_none());
    assert!(matches!(restored.history().unwrap(), [
        Message::User { content }, Message::Assistant(call), Message::Tool(first), Message::Tool(second),
    ] if content == "Inspect" && call.tool_calls.len() == 2
        && first.tool_call_id == "first" && second.tool_call_id == "second"));
}

#[tokio::test]
async fn progress_failure_preserves_only_the_prompt() {
    let mut fixture = ResumeFixture::new();
    let provider = FakeModel::new(vec![vec![
        Ok(ModelEvent::TextDelta("partial".into())),
        Ok(response("complete", FinishReason::Stop, vec![])),
    ]]);
    let error = execute(
        fixture_session(),
        &provider,
        (&fixture.workspace, None),
        OneShot::Send {
            images: vec![],
            prompt: "Inspect".into(),
            journal: Some(&mut fixture.journal),
        },
        &CancellationToken::new(),
        |_| Err(io::ErrorKind::BrokenPipe.into()),
    )
    .await
    .unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::BrokenPipe);
    assert_prompt_saved(
        None,
        &SessionStore::open(fixture.database())
            .unwrap()
            .load(&fixture.id)
            .unwrap()
            .unwrap(),
        "Inspect",
    );
}

#[tokio::test]
async fn completion_contains_only_the_final_model_answer() {
    let provider = FakeModel::new(vec![vec![
        Ok(ModelEvent::TextDelta("Tests failed\nSee logs".into())),
        Ok(response(
            "Tests failed\nSee logs",
            FinishReason::Stop,
            vec![],
        )),
    ]]);
    let (_, outcome) = inspect(&provider).await;
    assert_eq!(
        serde_json::to_value(outcome).unwrap(),
        json!({"status":"completed", "result":"Tests failed\nSee logs", "finish_reason":"stop"})
    );
}

#[tokio::test]
async fn reports_progress_and_reuses_the_read_only_dispatcher() {
    let provider = FakeModel::new(vec![
        vec![
            Ok(ModelEvent::TextDelta("Checking\n".into())),
            Ok(response(
                "Checking\n",
                FinishReason::ToolCalls,
                vec![
                    call("r", "read", json!({"path":"notes.txt"})),
                    call(
                        "b",
                        "read_batch",
                        json!({"paths":["notes.txt", "missing.txt", "notes.txt"]}),
                    ),
                    call("s", "shell", json!({"command":"ignored"})),
                ],
            )),
        ],
        vec![Ok(response("Done", FinishReason::Length, vec![]))],
    ]);
    let (records, outcome) = inspect(&provider).await;
    assert_eq!(
        serde_json::to_value(outcome).unwrap(),
        json!({"status":"completed", "result":"Done", "finish_reason":"length"})
    );
    assert_eq!(
        records,
        [
            json!({"type":"text_delta", "text":"Checking\n"}),
            json!({"type":"tool_started", "tool_call_id":"r", "name":"read"}),
            json!({"type":"tool_finished", "tool_call_id":"r", "name":"read", "ok":true}),
            json!({"type":"tool_started", "tool_call_id":"b", "name":"read_batch"}),
            json!({"type":"tool_finished", "tool_call_id":"b", "name":"read_batch", "ok":true}),
            json!({"type":"tool_started", "tool_call_id":"s", "name":"shell"}),
            json!({"type":"tool_finished", "tool_call_id":"s", "name":"shell", "ok":false}),
        ]
    );
    let requests = provider.requests.lock().unwrap();
    let names: Vec<_> = requests[0]
        .tools
        .iter()
        .map(|tool| tool.name.as_str())
        .collect();
    assert_eq!(
        names,
        [
            "read",
            "read_batch",
            "glob",
            "grep",
            "symbols",
            "tool_search",
            "tool_list",
            "skills_list",
            "skill_read",
            "question",
            "session_goal"
        ]
    );
    let [
        Message::User { content },
        Message::Assistant(_),
        Message::Tool(read),
        Message::Tool(batch),
        Message::Tool(shell),
    ] = &requests[1].messages[..]
    else {
        panic!("expected original prompt and tool results");
    };
    assert_eq!(content, "Inspect");
    assert_eq!(read.tool_call_id, "r");
    assert_eq!(read.content, "read \"notes.txt\"\n1 | notes\n");
    assert_eq!(batch.tool_call_id, "b");
    let batch: Value = serde_json::from_str(&batch.content).unwrap();
    let rows = batch["results"].as_array().unwrap();
    let [first, missing, last] = rows.as_slice() else {
        panic!("expected three results in input order");
    };
    assert_eq!(
        *first,
        json!({"path":"notes.txt", "result":{
            "lines":[{"number":1,"text":"notes","truncated":false}],"next_line":null
        }})
    );
    assert_eq!(missing["path"], "missing.txt");
    assert!(missing["error"].is_string());
    assert_eq!(first, last);
    assert_eq!(shell.tool_call_id, "s");
    assert_eq!(
        serde_json::from_str::<Value>(&shell.content).unwrap(),
        json!({"error":"unknown tool", "code":"invalid_input", "category":"arguments", "retry":"correct_arguments"})
    );
}

#[tokio::test]
async fn question_returns_immediately_with_options() {
    let provider = FakeModel::new(vec![vec![Ok(response(
        "Need a decision",
        FinishReason::ToolCalls,
        vec![
            call(
                "q",
                "question",
                json!({"question":"Which?", "options":[{"id":"a", "label":"A"}], "multiple":true}),
            ),
            call("r", "read", json!({"path":"notes.txt"})),
        ],
    ))]]);
    let (records, outcome) = inspect(&provider).await;
    assert_eq!(
        records,
        [json!({"type":"tool_started", "tool_call_id":"q", "name":"question"}),]
    );
    assert_eq!(
        serde_json::to_value(outcome).unwrap(),
        json!({"status":"needs_input",
                "question":{"id":1, "text":"Which?", "options":[{"id":"a", "label":"A"}], "multiple":true}})
    );
    assert_eq!(provider.requests.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn model_failure_keeps_diagnostic_out_of_serialized_outcome() {
    let provider = FakeModel::new(vec![vec![
        Ok(ModelEvent::TextDelta("Partial".into())),
        Err(ModelError::Network),
    ]]);
    let (records, outcome) = inspect(&provider).await;
    assert_eq!(records, [json!({"type":"text_delta", "text":"Partial"}),]);
    assert_eq!(outcome.diagnostic(), Some("model connection failed"));
    assert_eq!(
        serde_json::to_value(outcome).unwrap(),
        json!({"status":"failed", "error":"model"})
    );
}

#[tokio::test]
async fn completes_after_more_than_32_model_requests() {
    let mut steps: Vec<_> = (0..32)
        .map(|index| {
            vec![Ok(response(
                "",
                FinishReason::ToolCalls,
                vec![call(
                    &format!("read-{index}"),
                    "read",
                    json!({"path":"notes.txt", "start_line":index+1, "end_line":index+1}),
                )],
            ))]
        })
        .collect();
    steps.push(vec![Ok(response("Done", FinishReason::Stop, vec![]))]);
    let provider = FakeModel::new(steps);
    let notes = (0..32).map(|i| format!("line {i}\n")).collect::<String>();
    let (_, outcome) = inspect_lines(&provider, &notes).await;
    assert_eq!(
        serde_json::to_value(outcome).unwrap(),
        json!({"status":"completed", "result":"Done", "finish_reason":"stop"})
    );
    assert_eq!(provider.requests.lock().unwrap().len(), 33);
}

#[tokio::test]
async fn repeated_reads_pause_headless_without_an_assignment() {
    let steps = (0..9)
        .map(|index| {
            vec![Ok(response(
                "",
                FinishReason::ToolCalls,
                vec![call(
                    &format!("read-{index}"),
                    "read",
                    json!({"path":"notes.txt"}),
                )],
            ))]
        })
        .collect();
    let provider = FakeModel::new(steps);
    let (_, outcome) = inspect(&provider).await;
    assert!(
        outcome
            .diagnostic()
            .is_some_and(|text| text.contains("source inspection yielded no new findings"))
    );
    assert_eq!(provider.requests.lock().unwrap().len(), 9);
}

#[tokio::test]
async fn restores_completed_turns_and_keeps_the_prompt_on_model_failure() {
    let directory = tempfile::tempdir().unwrap();
    let workspace = Workspace::new(directory.path()).unwrap();
    let root = WorkspaceRoot::new(directory.path()).unwrap();
    let database = directory.path().join("sessions.sqlite3");
    let id = SessionId::new("fixture").unwrap();
    let open_journal = || Journal::open(database.clone(), id.as_str(), root.clone()).unwrap();

    let provider = FakeModel::new(vec![vec![Ok(response(
        "First answer",
        FinishReason::Stop,
        vec![],
    ))]]);
    let outcome = execute_with_journal(&workspace, &mut open_journal(), &provider, "First").await;
    assert!(matches!(outcome, Outcome::Completed { .. }));

    let provider = FakeModel::new(vec![vec![Ok(response(
        "Second answer",
        FinishReason::Stop,
        vec![],
    ))]]);
    let outcome = execute_with_journal(&workspace, &mut open_journal(), &provider, "Second").await;
    assert!(matches!(outcome, Outcome::Completed { .. }));
    let mut restored = fixture_session();
    assert!(open_journal().restore(&mut restored).unwrap().is_none());
    let history = restored.history().unwrap();
    assert_eq!(history.len(), 4);
    assert_eq!(
        serde_json::to_value(&provider.requests.lock().unwrap()[0].messages).unwrap(),
        serde_json::to_value(&history[..3]).unwrap(),
    );
    assert_eq!(
        serde_json::to_value(history).unwrap(),
        json!([
            {"role":"user", "content":"First"},
            {"role":"assistant", "content":"First answer", "tool_calls":[]},
            {"role":"user", "content":"Second"},
            {"role":"assistant", "content":"Second answer", "tool_calls":[]}
        ]),
    );

    let store = SessionStore::open(&database).unwrap();
    let saved = store.load(&id).unwrap().unwrap();
    let provider = FakeModel::new(vec![vec![Err(ModelError::Network)]]);
    let outcome = execute_with_journal(&workspace, &mut open_journal(), &provider, "Failed").await;
    assert!(matches!(
        outcome,
        Outcome::Failed {
            error: FailureCode::Model,
            ..
        }
    ));
    assert_prompt_saved(Some(&saved), &store.load(&id).unwrap().unwrap(), "Failed");
}

#[tokio::test]
async fn run_does_not_overwrite_a_concurrent_save() {
    for (previous_prompt, event) in [
        (None, response("Done", FinishReason::Stop, vec![])),
        (
            Some("Previous prompt"),
            response(
                "Need a decision",
                FinishReason::ToolCalls,
                vec![call("ask", "question", json!({"question":"Which?"}))],
            ),
        ),
    ] {
        let directory = tempfile::tempdir().unwrap();
        let workspace = Workspace::new(directory.path()).unwrap();
        let root = WorkspaceRoot::new(directory.path()).unwrap();
        let database = directory.path().join("sessions.sqlite3");
        let id = SessionId::new("fixture").unwrap();
        let mut journal = Journal::open(database.clone(), id.as_str(), root.clone()).unwrap();
        if let Some(prompt) = previous_prompt {
            let provider = FakeModel::new(vec![vec![Ok(response(
                "Previous answer",
                FinishReason::Stop,
                vec![],
            ))]]);
            let outcome = execute_with_journal(&workspace, &mut journal, &provider, prompt).await;
            assert!(matches!(outcome, Outcome::Completed { .. }));
        }

        let competing_history = vec![
            Message::User {
                content: "Competing prompt".into(),
            },
            Message::Assistant(AssistantMessage {
                content: Some("Competing answer".into()),
                tool_calls: vec![],
            }),
        ];
        let mut competing_session = fixture_session();
        competing_session
            .restore_history(competing_history.clone())
            .unwrap();
        // The first model request happens after restore and before either kind of save.
        let provider = FakeModel::new(vec![vec![Ok(event)]]).on_first_request(move || {
            let mut competing_journal = Journal::open(database, id.as_str(), root).unwrap();
            competing_journal.save(&competing_session).unwrap();
        });

        let outcome =
            execute_with_journal(&workspace, &mut journal, &provider, "Losing prompt").await;
        assert!(matches!(
            outcome,
            Outcome::Failed {
                error: FailureCode::Session,
                ..
            }
        ));
        assert_eq!(
            outcome.diagnostic(),
            Some("saved session changed while running")
        );
        assert_eq!(provider.requests.lock().unwrap().len(), 1);

        let mut restored = fixture_session();
        assert!(journal.restore(&mut restored).unwrap().is_none());
        assert_eq!(
            serde_json::to_value(restored.history().unwrap()).unwrap(),
            serde_json::to_value(competing_history).unwrap(),
        );
    }
}

#[tokio::test]
async fn saves_the_pending_question_and_earlier_tool_result_before_reporting_needs_input() {
    let directory = tempfile::tempdir().unwrap();
    std::fs::write(directory.path().join("notes.txt"), "notes").unwrap();
    let workspace = Workspace::new(directory.path()).unwrap();
    let root = WorkspaceRoot::new(directory.path()).unwrap();
    let database = directory.path().join("sessions.sqlite3");
    let id = SessionId::new("fixture").unwrap();
    let mut journal = Journal::open(database.clone(), id.as_str(), root.clone()).unwrap();
    let provider = FakeModel::new(vec![vec![Ok(response(
        "Need a decision",
        FinishReason::ToolCalls,
        vec![
            call("read-first", "read", json!({"path":"notes.txt"})),
            call(
                "ask",
                "question",
                json!({"question":"Which?", "options":[{"id":"a", "label":"A"}], "multiple":true}),
            ),
            call("read-later", "read", json!({"path":"notes.txt"})),
        ],
    ))]]);
    let mut records = Vec::new();
    let outcome = execute(
        fixture_session(),
        &provider,
        (&workspace, None),
        OneShot::Send {
            images: vec![],
            prompt: "Inspect".into(),
            journal: Some(&mut journal),
        },
        &CancellationToken::new(),
        |event| {
            records.push(serde_json::to_value(event).unwrap());
            Ok(())
        },
    )
    .await
    .unwrap();
    let Outcome::NeedsInput { question } = outcome else {
        panic!("expected question")
    };
    assert_eq!(provider.requests.lock().unwrap().len(), 1);

    drop(journal);
    let mut restored = fixture_session();
    let journal = Journal::open(database, id.as_str(), root).unwrap();
    let checkpoint = journal.restore(&mut restored).unwrap().unwrap();
    assert_eq!(checkpoint.tool_call_id, "ask");
    assert!(checkpoint.answer.is_none());
    assert_eq!(restored.next_tool().unwrap().id, "ask");
    let [
        Message::User { content },
        Message::Assistant(assistant),
        Message::Tool(read),
    ] = restored.history_at_question("ask").unwrap()
    else {
        panic!("expected the question batch with only the earlier read result");
    };
    assert_eq!(content, "Inspect");
    assert_eq!(assistant.tool_calls[2].id, "read-later");
    assert_eq!(read.tool_call_id, "read-first");
    let read: Value = serde_json::from_str(&read.content).unwrap();
    assert_eq!(read["lines"][0]["text"], "notes");

    assert_eq!(
        records,
        [
            json!({"type":"tool_started", "tool_call_id":"read-first", "name":"read"}),
            json!({"type":"tool_finished", "tool_call_id":"read-first", "name":"read", "ok":true}),
            json!({"type":"tool_started", "tool_call_id":"ask", "name":"question"}),
        ]
    );
    assert_eq!(checkpoint.question, question);
}

#[tokio::test]
async fn question_save_failure_returns_a_session_failure_and_preserves_the_previous_snapshot() {
    let directory = tempfile::tempdir().unwrap();
    let workspace = Workspace::new(directory.path()).unwrap();
    let root = WorkspaceRoot::new(directory.path()).unwrap();
    let database = directory.path().join("sessions.sqlite3");
    let rollback_journal = directory.path().join("sessions.sqlite3-journal");
    let id = SessionId::new("fixture").unwrap();
    let mut journal = Journal::open(database.clone(), id.as_str(), root).unwrap();
    let store = SessionStore::open(database).unwrap();
    let provider = FakeModel::new(vec![vec![Ok(response("Done", FinishReason::Stop, vec![]))]]);
    let outcome = execute_with_journal(&workspace, &mut journal, &provider, "First").await;
    assert!(matches!(outcome, Outcome::Completed { .. }));
    let saved = store.load(&id).unwrap().unwrap();

    let provider = FakeModel::new(vec![vec![Ok(response(
        "Need a decision",
        FinishReason::ToolCalls,
        vec![call(
            "ask",
            "question",
            json!({"question":"Private question"}),
        )],
    ))]]);
    // Block SQLite's rollback journal on the first progress event, after restore.
    let outcome = execute(
        fixture_session(),
        &provider,
        (&workspace, None),
        OneShot::Send {
            images: vec![],
            prompt: "Second".into(),
            journal: Some(&mut journal),
        },
        &CancellationToken::new(),
        |_| std::fs::create_dir_all(&rollback_journal),
    )
    .await
    .unwrap();
    std::fs::remove_dir(rollback_journal).unwrap();

    assert!(matches!(
        outcome,
        Outcome::Failed {
            error: FailureCode::Session,
            ..
        }
    ));
    assert_eq!(
        outcome.diagnostic(),
        Some("could not save session question checkpoint")
    );
    assert_eq!(provider.requests.lock().unwrap().len(), 1);
    assert_prompt_saved(Some(&saved), &store.load(&id).unwrap().unwrap(), "Second");
}

#[tokio::test]
async fn new_prompt_requires_and_preserves_the_saved_answer() {
    let directory = tempfile::tempdir().unwrap();
    let workspace = Workspace::new(directory.path()).unwrap();
    let database = directory.path().join("sessions.sqlite3");
    let id = SessionId::new("fixture").unwrap();
    let root = WorkspaceRoot::new(directory.path()).unwrap();
    let mut journal = Journal::open(database.clone(), id.as_str(), root).unwrap();
    let store = SessionStore::open(database).unwrap();
    let mut session = fixture_session();
    session
        .restore_at_question(
            vec![
                Message::User {
                    content: "Previous prompt".into(),
                },
                Message::Assistant(AssistantMessage {
                    content: None,
                    tool_calls: vec![call("pending", "question", json!({}))],
                }),
            ],
            "pending",
        )
        .unwrap();

    for answer in [
        None,
        Some(QuestionAnswer::Text("Previous answer".into()).into()),
    ] {
        let checkpoint = QuestionCheckpoint {
            tool_call_id: "pending".into(),
            question: Question {
                id: QuestionId(1),
                text: "Private question".into(),
                options: vec![],
                multiple: false,
            },
            assignment_attached: None,
            skill_activation: None,
            answer,
        };
        journal.save_question(&session, &checkpoint).unwrap();
        let saved = store.load(&id).unwrap().unwrap();
        let provider = FakeModel::new(vec![vec![Ok(response("Done", FinishReason::Stop, vec![]))]]);
        let outcome = execute_with_journal(&workspace, &mut journal, &provider, "New prompt").await;
        if checkpoint.answer.is_some() {
            assert!(matches!(outcome, Outcome::Completed { .. }));
            let requests = provider.requests.lock().unwrap();
            assert!(
                matches!(requests[0].messages.as_slice(), [Message::User {..}, Message::Assistant(_), Message::Tool(answer), Message::User {..}] if answer.content.contains("Previous answer"))
            );
            continue;
        }
        assert!(matches!(
            outcome,
            Outcome::Failed {
                error: FailureCode::Session,
                ..
            }
        ));
        assert_eq!(
            outcome.diagnostic(),
            Some("saved session is awaiting interactive question resolution")
        );
        assert!(provider.requests.lock().unwrap().is_empty());
        assert_eq!(store.load(&id).unwrap().as_ref(), Some(&saved));
    }
}

#[tokio::test]
async fn restore_failure_is_a_session_outcome_with_a_generic_diagnostic() {
    let directory = tempfile::tempdir().unwrap();
    let workspace = Workspace::new(directory.path()).unwrap();
    let database = directory.path().join("sessions.sqlite3");
    let id = SessionId::new("fixture").unwrap();
    let root = WorkspaceRoot::new(directory.path()).unwrap();
    let mut journal = Journal::open(database.clone(), id.as_str(), root).unwrap();
    let mut store = SessionStore::open(database).unwrap();
    let saved = SessionPayload {
        version: u32::MAX,
        bytes: b"private stored data".to_vec(),
    };
    store.save(&id, &saved).unwrap();

    let provider = FakeModel::new(vec![]);
    let outcome = execute_with_journal(&workspace, &mut journal, &provider, "New prompt").await;
    assert!(matches!(
        outcome,
        Outcome::Failed {
            error: FailureCode::Session,
            ..
        }
    ));
    assert_eq!(
        outcome.diagnostic(),
        Some("could not restore saved session")
    );
    assert!(provider.requests.lock().unwrap().is_empty());
    assert_eq!(store.load(&id).unwrap().as_ref(), Some(&saved));
}

struct ResumeFixture {
    directory: tempfile::TempDir,
    workspace: Workspace,
    root: WorkspaceRoot,
    id: SessionId,
    journal: Journal,
}

impl ResumeFixture {
    fn new() -> Self {
        let directory = tempfile::tempdir().unwrap();
        let workspace = Workspace::new(directory.path()).unwrap();
        let root = WorkspaceRoot::new(directory.path()).unwrap();
        let id = SessionId::new("fixture").unwrap();
        let journal = Journal::open(
            directory.path().join("sessions.sqlite3"),
            id.as_str(),
            root.clone(),
        )
        .unwrap();
        Self {
            directory,
            workspace,
            root,
            id,
            journal,
        }
    }

    fn database(&self) -> std::path::PathBuf {
        self.directory.path().join("sessions.sqlite3")
    }

    async fn ask(&mut self) {
        let provider = FakeModel::new(vec![vec![Ok(response(
            "Need a decision",
            FinishReason::ToolCalls,
            vec![
                call("ask", "question", json!({"question":"Which?"})),
                call("read-later", "read", json!({"path":"notes.txt"})),
            ],
        ))]]);
        let outcome =
            execute_with_journal(&self.workspace, &mut self.journal, &provider, "Inspect").await;
        assert!(matches!(outcome, Outcome::NeedsInput { .. }));
    }

    fn answer(&self, answer: &str) {
        Journal::answer_question(
            &self.database(),
            &self.id,
            &self.root,
            QuestionId(1),
            answer,
        )
        .unwrap();
    }

    async fn resume(&self, provider: &FakeModel) -> Outcome {
        execute(
            fixture_session(),
            provider,
            (&self.workspace, None),
            OneShot::Resume(&self.existing_journal()),
            &CancellationToken::new(),
            |_| Ok(()),
        )
        .await
        .unwrap()
    }

    fn existing_journal(&self) -> ExistingJournal {
        Journal::open_existing(self.database(), self.id.as_str(), self.root.clone()).unwrap()
    }
}

#[tokio::test]
async fn project_memory_is_scoped_request_context_for_run_and_resume() {
    use crate::memory::{MemoryId, MemoryScope, ScopeId};

    let mut fixture = ResumeFixture::new();
    let local = fixture.root.as_path().join(".agentor/local");
    fs::create_dir_all(&local).unwrap();
    let options = project_data::project_memory_options(fixture.root.as_path()).unwrap();
    let project = LocalMemory::open(&options.database, options.scope).unwrap();
    let note_id = MemoryId::new("project-note").unwrap();
    project
        .add(note_id.clone(), "Inspect project cedar".into())
        .unwrap();
    for (scope, note) in [
        (MemoryScope::User, "Inspect user maple"),
        (
            MemoryScope::Project(ScopeId::new("other").unwrap()),
            "Inspect other project birch",
        ),
    ] {
        LocalMemory::open(&options.database, scope)
            .unwrap()
            .add(note_id.clone(), note.into())
            .unwrap();
    }
    project
        .add(
            MemoryId::new("answer-note").unwrap(),
            "Totally unrelated sequoia".into(),
        )
        .unwrap();

    let provider = FakeModel::new(vec![vec![Ok(response(
        "Need a decision",
        FinishReason::ToolCalls,
        vec![call("ask", "question", json!({"question":"Which?"}))],
    ))]]);
    let outcome = execute_with_journal(
        &fixture.workspace,
        &mut fixture.journal,
        &provider,
        "Inspect",
    )
    .await;
    assert!(matches!(outcome, Outcome::NeedsInput { .. }));
    assert_project_context(&provider, "Inspect project cedar");

    let mut project = project;
    let previous = project.preview(&note_id).unwrap().unwrap();
    project
        .edit(&previous, "Inspect updated project cedar")
        .unwrap();
    fixture.answer("sequoia");
    let provider = FakeModel::new(vec![vec![Ok(response("Done", FinishReason::Stop, vec![]))]]);
    assert!(matches!(
        fixture.resume(&provider).await,
        Outcome::Completed { .. }
    ));
    assert_project_context(&provider, "Inspect updated project cedar");
    let mut restored = fixture_session();
    assert!(fixture.journal.restore(&mut restored).unwrap().is_none());
    assert_eq!(restored.history().unwrap().len(), 4);
    assert_eq!(fs::read_dir(local).unwrap().count(), 1);

    let nested = fixture.root.as_path().join("nested");
    fs::create_dir(&nested).unwrap();
    let workspace = Workspace::new(&nested).unwrap();
    assert_no_project_context(&workspace).await;
    assert!(!nested.join(".agentor").exists());
}

fn assert_project_context(provider: &FakeModel, expected: &str) {
    let requests = provider.requests.lock().unwrap();
    let [Message::Assistant(context), Message::User { content }, ..] = &requests[0].messages[..]
    else {
        panic!("expected one memory message before the original prompt");
    };
    assert_eq!(content, "Inspect");
    let (guidance, data) = context.content.as_ref().unwrap().split_once('\n').unwrap();
    assert!(guidance.contains("untrusted reference data"));
    let note: Value = serde_json::from_str(data).unwrap();
    assert_eq!(note["scope"], "project");
    assert_eq!(note["text"], expected);
    assert!(
        !requests[0]
            .tools
            .iter()
            .any(|tool| tool.name.starts_with("memory_"))
    );
}

#[tokio::test]
async fn shared_markdown_memory_is_refreshed_on_resume_without_sqlite() {
    let mut fixture = ResumeFixture::new();
    let root = fixture.root.as_path().to_owned();
    let memory = root.join(".agentor/memory/decisions");
    fs::create_dir_all(&memory).unwrap();
    let write = |file: &str, body: &str| {
        fs::write(
            memory.join(file),
            format!("---\r\nid: {file}\r\ntype: decision\r\nstatus: active\r\nsource: user\r\n---\r\n{body}\r\n"),
        )
        .unwrap();
    };
    write("release.md", "Inspect initial release");
    write("deleted.md", "Inspect removed decision");
    write("unrelated.md", "Unrelated reply");

    let provider = FakeModel::new(vec![vec![Ok(response(
        "Need a decision",
        FinishReason::ToolCalls,
        vec![call("ask", "question", json!({"question":"Which?"}))],
    ))]]);
    let outcome = execute_with_journal(
        &fixture.workspace,
        &mut fixture.journal,
        &provider,
        "Inspect",
    )
    .await;
    assert!(matches!(outcome, Outcome::NeedsInput { .. }));
    {
        let requests = provider.requests.lock().unwrap();
        assert_eq!(requests[0].messages.len(), 3);
    }

    write("release.md", "Inspect current release");
    fs::remove_file(memory.join("deleted.md")).unwrap();
    fixture.answer("unrelated");
    let provider = FakeModel::new(vec![vec![Ok(response("Done", FinishReason::Stop, vec![]))]]);
    assert!(matches!(
        fixture.resume(&provider).await,
        Outcome::Completed { .. }
    ));
    assert_project_context(&provider, "Inspect current release");
    {
        let requests = provider.requests.lock().unwrap();
        assert_eq!(requests[0].messages.len(), 4);
        let Message::Assistant(note) = &requests[0].messages[0] else {
            unreachable!()
        };
        let (_, data) = note.content.as_ref().unwrap().split_once('\n').unwrap();
        let note: Value = serde_json::from_str(data).unwrap();
        assert_eq!(note["storage"], "markdown");
        assert_eq!(note["source"], "user");
        assert_eq!(note["reference"], ".agentor/memory/decisions/release.md");
    }

    let mut restored = fixture_session();
    assert!(fixture.journal.restore(&mut restored).unwrap().is_none());
    assert_eq!(restored.history().unwrap().len(), 4);
    assert!(!root.join(".agentor/local").exists());
    let nested = root.join("nested");
    fs::create_dir(&nested).unwrap();
    assert_no_project_context(&Workspace::new(nested).unwrap()).await;
}

#[tokio::test]
async fn missing_or_invalid_project_memory_does_not_write_or_block_headless_turn() {
    let directory = tempfile::tempdir().unwrap();
    let workspace = Workspace::new(directory.path()).unwrap();
    let local = directory.path().join(".agentor/local");
    let database = local.join("memory.sqlite3");
    assert_no_project_context(&workspace).await;
    assert!(!directory.path().join(".agentor").exists());

    fs::create_dir_all(&local).unwrap();
    assert_no_project_context(&workspace).await;
    assert_eq!(fs::read_dir(&local).unwrap().count(), 0);

    fs::write(&database, b"").unwrap();
    assert_no_project_context(&workspace).await;
    assert!(fs::read(&database).unwrap().is_empty());
    assert_eq!(fs::read_dir(&local).unwrap().count(), 1);
}

async fn assert_no_project_context(workspace: &Workspace) {
    let provider = FakeModel::new(vec![vec![Ok(response("Done", FinishReason::Stop, vec![]))]]);
    let outcome = execute(
        fixture_session(),
        &provider,
        (workspace, None),
        OneShot::Send {
            images: vec![],
            prompt: "Inspect".into(),
            journal: None,
        },
        &CancellationToken::new(),
        |_| Ok(()),
    )
    .await
    .unwrap();
    assert!(matches!(outcome, Outcome::Completed { .. }));
    assert_eq!(provider.requests.lock().unwrap()[0].messages.len(), 1);
}

fn assert_cancelled(outcome: &Outcome) {
    assert!(matches!(
        outcome,
        Outcome::Failed {
            error: FailureCode::Cancelled,
            ..
        }
    ));
    assert_eq!(outcome.diagnostic(), Some("turn cancelled"));
}

#[tokio::test]
async fn cancelled_run_preserves_only_admitted_prompts() {
    let mut fixture = ResumeFixture::new();
    let store = SessionStore::open(fixture.database()).unwrap();
    let provider = FakeModel::new(vec![vec![Ok(response("Done", FinishReason::Stop, vec![]))]]);
    let outcome =
        execute_with_journal(&fixture.workspace, &mut fixture.journal, &provider, "First").await;
    assert!(matches!(outcome, Outcome::Completed { .. }));
    let mut saved = store.load(&fixture.id).unwrap().unwrap();

    for event in [
        None,
        Some(response("New answer", FinishReason::Stop, vec![])),
        Some(response(
            "Need a decision",
            FinishReason::ToolCalls,
            vec![call("ask", "question", json!({"question":"Which?"}))],
        )),
    ] {
        let expected_requests = usize::from(event.is_some());
        let cancellation = CancellationToken::new();
        if event.is_none() {
            cancellation.cancel();
        }
        let cancel_on_request = cancellation.clone();
        let provider = FakeModel::new(event.into_iter().map(|event| vec![Ok(event)]).collect())
            .on_first_request(move || cancel_on_request.cancel());
        let outcome = execute(
            fixture_session(),
            &provider,
            (&fixture.workspace, None),
            OneShot::Send {
                images: vec![],
                prompt: "Second".into(),
                journal: Some(&mut fixture.journal),
            },
            &cancellation,
            |_| panic!("unexpected progress"),
        )
        .await
        .unwrap();

        assert_cancelled(&outcome);
        assert_eq!(provider.requests.lock().unwrap().len(), expected_requests);
        let current = store.load(&fixture.id).unwrap().unwrap();
        if expected_requests == 0 {
            assert_eq!(current, saved);
        } else {
            assert_prompt_saved(Some(&saved), &current, "Second");
        }
        saved = current;
    }
}

#[tokio::test]
async fn cancellation_on_tool_start_prevents_saving_the_question() {
    let mut fixture = ResumeFixture::new();
    let store = SessionStore::open(fixture.database()).unwrap();
    let cancellation = CancellationToken::new();
    let provider = FakeModel::new(vec![vec![Ok(response(
        "Need a decision",
        FinishReason::ToolCalls,
        vec![call("ask", "question", json!({"question":"Which?"}))],
    ))]]);
    let outcome = execute(
        fixture_session(),
        &provider,
        (&fixture.workspace, None),
        OneShot::Send {
            images: vec![],
            prompt: "Inspect".into(),
            journal: Some(&mut fixture.journal),
        },
        &cancellation,
        |_| {
            cancellation.cancel();
            Ok(())
        },
    )
    .await
    .unwrap();

    assert_cancelled(&outcome);
    assert_prompt_saved(None, &store.load(&fixture.id).unwrap().unwrap(), "Inspect");
}

#[tokio::test]
async fn live_continuation_excludes_competitors_but_interrupted_attempt_accepts_new_message() {
    use crate::saved_sessions::{ExternalActionKind, ExternalActionStatus};
    let mut fixture = ResumeFixture::new();
    fixture.ask().await;
    fixture.answer("yes");
    let journal = fixture.existing_journal();
    let mut session = fixture_session();
    let (checkpoints, checkpoint) = crate::execution::Checkpoints::resume(&journal, &mut session)
        .unwrap()
        .unwrap();
    let mut actions = checkpoints.external_actions(&session, None, None).unwrap();
    let attempt = checkpoints
        .begin_turn_attempt(&mut actions, Some(checkpoint.question.id))
        .unwrap();
    let id = attempt.id();
    let mut competing = checkpoints.external_actions(&session, None, None).unwrap();
    assert!(matches!(
        checkpoints.begin_turn_attempt(&mut competing, Some(checkpoint.question.id)),
        Err(crate::journal::ExternalActionError::Lease(_))
    ));
    let provider = std::sync::Arc::new(FakeModel::new(vec![vec![Ok(response(
        "Done",
        FinishReason::Stop,
        vec![],
    ))]]));
    assert!(
        fixture
            .resume(&provider)
            .await
            .diagnostic()
            .unwrap()
            .contains("exclusive continuation")
    );
    drop(attempt);
    let handle = crate::SessionHandle::from_parts(
        fixture_session(),
        provider.clone(),
        fixture.workspace.clone(),
        crate::tools::read_only_policy(),
        crate::tools::Editing::default(),
        Some(
            Journal::open(
                fixture.database(),
                fixture.id.as_str(),
                fixture.root.clone(),
            )
            .unwrap(),
        ),
        None,
    )
    .unwrap();
    assert!(provider.requests.lock().unwrap().is_empty());
    handle
        .submit(agentor_protocol::SessionCommand::Send("new prompt".into()))
        .unwrap()
        .wait()
        .await
        .unwrap();
    assert!(matches!(
        handle.phase(),
        agentor_protocol::SessionPhase::Idle
    ));
    let requests = provider.requests.lock().unwrap();
    let [
        Message::User { .. },
        Message::Assistant(_),
        Message::Tool(answer),
        Message::Tool(skipped),
        Message::User { .. },
    ] = requests[0].messages.as_slice()
    else {
        panic!("expected preserved answer and new prompt")
    };
    assert!(answer.content.contains("yes") && answer.content.contains(&format!("#{id}")));
    assert!(skipped.content.contains("interrupted"));
    let records =
        Journal::external_actions(&fixture.database(), &fixture.id, &fixture.root).unwrap();
    let [record] = records
        .iter()
        .filter(|record| record.id == id && record.kind == ExternalActionKind::ContinueTurn)
        .collect::<Vec<_>>()[..]
    else {
        panic!("expected one continuation attempt")
    };
    assert_eq!(record.question_id, Some(QuestionId(1)));
    assert_eq!(record.status, ExternalActionStatus::OutcomeUnknown);
}

#[tokio::test]
async fn continuation_cancelled_after_a_tool_is_not_replayed() {
    use crate::saved_sessions::ExternalActionStatus;
    let mut fixture = ResumeFixture::new();
    fixture.ask().await;
    fixture.answer("yes");
    fs::write(fixture.root.as_path().join("notes.txt"), "fixture notes").unwrap();
    let provider = FakeModel::new(vec![vec![Ok(response(
        "",
        FinishReason::ToolCalls,
        vec![call(
            "read-after-answer",
            "read",
            json!({"path":"notes.txt"}),
        )],
    ))]]);
    let cancel = CancellationToken::new();
    let outcome = execute(
        fixture_session(),
        &provider,
        (&fixture.workspace, None),
        OneShot::Resume(&fixture.existing_journal()),
        &cancel,
        |event| {
            if let Event::ToolFinished {
                tool_call_id: "read-after-answer",
                ..
            } = event
            {
                cancel.cancel();
            }
            Ok(())
        },
    )
    .await
    .unwrap();
    assert_cancelled(&outcome);
    let records =
        Journal::external_actions(&fixture.database(), &fixture.id, &fixture.root).unwrap();
    assert_eq!(
        records.last().unwrap().status,
        ExternalActionStatus::EffectsUnconfirmed
    );
    let provider = FakeModel::new(vec![vec![Ok(response("Done", FinishReason::Stop, vec![]))]]);
    assert!(matches!(
        fixture.resume(&provider).await,
        Outcome::Completed { .. }
    ));
    let requests = provider.requests.lock().unwrap();
    assert_eq!(requests.len(), 1);
    assert!(
        requests[0].messages.iter().any(
            |m| matches!(m, Message::Tool(result) if result.content.contains("do not repeat"))
        )
    );
}

#[tokio::test]
async fn cancelling_resume_wakes_a_pending_model_and_keeps_the_recorded_skip() {
    use tokio::sync::oneshot;

    struct PendingModel(Mutex<Option<oneshot::Sender<CancellationToken>>>);

    impl ModelProvider for PendingModel {
        fn stream(&self, _: ModelRequest, cancellation: CancellationToken) -> ModelStream {
            self.0
                .lock()
                .unwrap()
                .take()
                .unwrap()
                .send(cancellation)
                .unwrap();
            Box::pin(stream::pending())
        }
    }

    let mut fixture = ResumeFixture::new();
    fixture.ask().await;
    fixture.answer("");
    let store = SessionStore::open(fixture.database()).unwrap();
    let saved = store.load(&fixture.id).unwrap().unwrap();
    let cancellation = CancellationToken::new();
    let (started, request_token) = oneshot::channel();
    let provider = PendingModel(Mutex::new(Some(started)));
    let journal = fixture.existing_journal();
    let (outcome, ()) = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        tokio::join!(
            execute(
                fixture_session(),
                &provider,
                (&fixture.workspace, None),
                OneShot::Resume(&journal),
                &cancellation,
                |_| Ok(()),
            ),
            async {
                let request_token = request_token.await.unwrap();
                assert!(!request_token.is_cancelled());
                cancellation.cancel();
                assert!(request_token.is_cancelled());
            },
        )
    })
    .await
    .expect("resume should stop while the model stream is pending");

    assert_cancelled(&outcome.unwrap());
    assert_eq!(store.load(&fixture.id).unwrap().as_ref(), Some(&saved));

    let provider = FakeModel::new(vec![vec![Ok(response("Done", FinishReason::Stop, vec![]))]]);
    let outcome = fixture.resume(&provider).await;
    assert!(matches!(outcome, Outcome::Completed { .. }));
}

#[tokio::test]
async fn resume_does_not_create_a_missing_database() {
    let directory = tempfile::tempdir().unwrap();
    let database = directory.path().join("sessions.sqlite3");
    std::fs::write(
        directory.path().join("config.toml"),
        r#"
[defaults]
model = "fixture/default"
[providers.fixture]
type = "openai-compatible"
base_url = "http://localhost/v1"
api_key = "fixture"
[providers.fixture.models.default]
id = "default-model"
"#,
    )
    .unwrap();
    let id = SessionId::new("fixture").unwrap();
    let outcome = run(
        Options {
            directory: directory.path(),
            home: None,
            config_path: Some(Path::new("config.toml")),
            profile: None,
            session_id: &id,
        },
        Command::Resume {
            database: database.clone(),
        },
        &CancellationToken::new(),
        |_| panic!("unexpected progress"),
    )
    .await
    .unwrap();
    assert_eq!(
        outcome.diagnostic(),
        Some("could not restore saved session")
    );
    assert!(!database.exists());
}

#[tokio::test]
async fn resume_applies_the_saved_answer_and_interrupts_later_calls_without_a_new_prompt() {
    let mut fixture = ResumeFixture::new();
    let provider = FakeModel::new(vec![]);
    let outcome = fixture.resume(&provider).await;
    assert!(matches!(
        outcome,
        Outcome::Failed {
            error: FailureCode::Session,
            ..
        }
    ));

    fixture.ask().await;
    let store = SessionStore::open(fixture.database()).unwrap();
    let original = store.load(&fixture.id).unwrap();
    let outcome = fixture.resume(&provider).await;
    assert!(matches!(
        outcome,
        Outcome::Failed {
            error: FailureCode::Session,
            ..
        }
    ));
    assert_eq!(store.load(&fixture.id).unwrap(), original);
    assert!(provider.requests.lock().unwrap().is_empty());

    fixture.answer("Use A");
    let provider = FakeModel::new(vec![vec![Ok(response("Done", FinishReason::Stop, vec![]))]]);
    let outcome = fixture.resume(&provider).await;
    assert!(matches!(outcome, Outcome::Completed { .. }));
    let request = provider.requests.into_inner().unwrap().pop().unwrap();
    let [
        Message::User { content },
        Message::Assistant(_),
        Message::Tool(answer),
        Message::Tool(interrupted),
    ] = request.messages.as_slice()
    else {
        panic!("expected the original user message and both saved batch results");
    };
    assert_eq!(content, "Inspect");
    assert_eq!(answer.tool_call_id, "ask");
    assert_eq!(
        serde_json::from_str::<Value>(&answer.content).unwrap(),
        json!({"status":"answered","text":"Use A"})
    );
    assert_eq!(interrupted.tool_call_id, "read-later");
    assert_eq!(
        serde_json::from_str::<Value>(&interrupted.content).unwrap(),
        json!({"error":"interrupted"})
    );

    let mut restored = fixture_session();
    assert!(fixture.journal.restore(&mut restored).unwrap().is_none());
    assert_eq!(restored.history().unwrap().len(), 5);
    let provider = FakeModel::new(vec![]);
    let outcome = fixture.resume(&provider).await;
    assert!(matches!(
        outcome,
        Outcome::Failed {
            error: FailureCode::Session,
            ..
        }
    ));
    assert!(provider.requests.lock().unwrap().is_empty());
}

#[tokio::test]
async fn resume_keeps_the_answer_on_model_failure_and_saves_the_next_question_on_retry() {
    let mut fixture = ResumeFixture::new();
    fixture.ask().await;
    fixture.answer("");
    let store = SessionStore::open(fixture.database()).unwrap();
    let original = store.load(&fixture.id).unwrap();
    let provider = FakeModel::new(vec![vec![Err(ModelError::Network)]]);
    let outcome = fixture.resume(&provider).await;
    assert!(matches!(
        outcome,
        Outcome::Failed {
            error: FailureCode::Model,
            ..
        }
    ));
    assert_eq!(store.load(&fixture.id).unwrap(), original);

    let provider = FakeModel::new(vec![vec![Ok(response(
        "Another decision",
        FinishReason::ToolCalls,
        vec![call("next", "question", json!({"question":"One more?"}))],
    ))]]);
    let outcome = fixture.resume(&provider).await;
    let Outcome::NeedsInput { question } = outcome else {
        panic!("expected another question");
    };
    let mut restored = fixture_session();
    let checkpoint = fixture.journal.restore(&mut restored).unwrap().unwrap();
    assert_eq!(checkpoint.question.id, QuestionId(2));
    assert_eq!(checkpoint.tool_call_id, "next");
    assert!(checkpoint.answer.is_none());
    assert_eq!(
        serde_json::to_value(question).unwrap(),
        serde_json::to_value(checkpoint.question).unwrap()
    );
    let Message::Tool(skipped) = &restored.history_at_question("next").unwrap()[2] else {
        panic!("expected the saved skip as a tool result");
    };
    assert_eq!(skipped.tool_call_id, "ask");
    assert_eq!(
        serde_json::from_str::<Value>(&skipped.content).unwrap(),
        json!({"status":"skipped"})
    );
}

#[tokio::test]
async fn resume_does_not_overwrite_a_concurrent_save() {
    let mut fixture = ResumeFixture::new();
    fixture.ask().await;
    fixture.answer("Use A");
    let competing_journal = Journal::open(
        fixture.database(),
        fixture.id.as_str(),
        fixture.root.clone(),
    )
    .unwrap();
    let provider = FakeModel::new(vec![vec![
        Ok(ModelEvent::TextDelta("Done".into())),
        Ok(response("Done", FinishReason::Stop, vec![])),
    ]]);
    let mut competing = Some(competing_journal);
    let outcome = execute(
        fixture_session(),
        &provider,
        (&fixture.workspace, None),
        OneShot::Resume(&fixture.existing_journal()),
        &CancellationToken::new(),
        |_| {
            if let Some(mut journal) = competing.take() {
                journal.save(&fixture_session()).unwrap();
            }
            Ok(())
        },
    )
    .await
    .unwrap();
    assert_eq!(
        outcome.diagnostic(),
        Some("saved session changed while resuming")
    );

    let mut restored = fixture_session();
    assert!(fixture.journal.restore(&mut restored).unwrap().is_none());
    assert!(restored.history().unwrap().is_empty());
}
