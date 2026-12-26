use std::{collections::VecDeque, fs, sync::Mutex};

use crate::{
    session_store::SessionTape,
    test_support::{fixture_tape, refuse_records},
};
use agentor_model::{
    AssistantMessage, FinishReason, Message, ModelError, ModelEvent, ModelRequest, ModelResponse,
    ModelStream, ToolCall,
};
use agentor_protocol::QuestionId;
use agentor_storage::SessionId;
use agentor_workspace::WorkspaceRoot;
use futures_util::{StreamExt, stream};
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
        // A model without a scripted answer keeps the turn waiting.
        match self.responses.lock().unwrap().pop_front() {
            Some(events) => Box::pin(stream::iter(events)),
            None => Box::pin(stream::pending()),
        }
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
            continuation: None,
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
        (
            OneShot::Send {
                images: vec![],
                prompt: "Inspect".into(),
            },
            None,
        ),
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
        (
            OneShot::Send {
                images: vec![],
                prompt: "Inspect".into(),
            },
            None,
        ),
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
    Session::new("fake".into(), "inspect".into(), Vec::new())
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
    let mut dispatcher = crate::runtime::session_dispatcher(
        &workspace,
        policy,
        tools::Editing::default(),
        Default::default(),
        Default::default(),
    );
    dispatcher.install_catalog(&mut session).unwrap();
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
        assert_eq!(guidance.contains("load move"), can_edit);
        assert_eq!(guidance.contains("load mkdir"), can_edit);
        assert!(guidance.contains("load web_download"));
        for name in ["web_search", "web_fetch"] {
            assert!(request.tools.iter().any(|tool| tool.name == name));
        }
        assert!(!request.tools.iter().any(|tool| tool.name == "web_download"));
        assert_eq!(
            request.tools.iter().any(|tool| tool.name == "shell"),
            can_edit
        );
        assert!(!request.tools.iter().any(|tool| tool.name == "exec"));
        // Every command would load it later and change the start of the request.
        assert_eq!(
            request.tools.iter().any(|tool| tool.name == "process_log"),
            can_edit
        );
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
            "tool_called",
            "tool_called",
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

async fn execute_saved(
    workspace: &Workspace,
    tape: SessionTape,
    provider: &FakeModel,
    prompt: &str,
) -> Outcome {
    execute(
        fixture_session(),
        provider,
        (workspace, None),
        (
            OneShot::Send {
                images: vec![],
                prompt: prompt.into(),
            },
            Some(tape),
        ),
        &CancellationToken::new(),
        |_| Ok(()),
    )
    .await
    .unwrap()
}

/// The dialogue on the tape, with the step of an open question.
fn dialogue(tape: &SessionTape) -> Vec<Message> {
    let restored = tape.restore().unwrap();
    restored
        .question_history
        .unwrap_or(restored.history)
        .messages
}

fn assert_prompt_saved(mut previous: Vec<Message>, tape: &SessionTape, prompt: &str) {
    previous.push(Message::User {
        content: prompt.into(),
    });
    assert!(dialogue(tape) == previous);
    assert!(tape.restore().unwrap().question.is_none());
}

#[tokio::test]
async fn tool_batch_is_saved_before_a_failing_next_model_request() {
    let fixture = ResumeFixture::new();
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
    let outcome = execute_saved(&fixture.workspace, fixture.tape(), &provider, "Inspect").await;
    assert!(matches!(
        outcome,
        Outcome::Failed {
            error: FailureCode::Model,
            ..
        }
    ));
    assert_eq!(provider.requests.lock().unwrap().len(), 2);

    assert!(matches!(dialogue(&fixture.tape()).as_slice(), [
        Message::User { content }, Message::Assistant(call), Message::Tool(first), Message::Tool(second),
    ] if content == "Inspect" && call.tool_calls.len() == 2
        && first.tool_call_id == "first" && second.tool_call_id == "second"));
}

#[tokio::test]
async fn a_failed_delivery_stops_the_turn_and_keeps_the_prompt() {
    let fixture = ResumeFixture::new();
    let provider = FakeModel::new(vec![vec![Ok(response(
        "",
        FinishReason::ToolCalls,
        vec![call("search", "tool_list", json!({}))],
    ))]]);
    let error = execute(
        fixture_session(),
        &provider,
        (&fixture.workspace, None),
        (
            OneShot::Send {
                images: vec![],
                prompt: "Inspect".into(),
            },
            Some(fixture.tape()),
        ),
        &CancellationToken::new(),
        |_| Err(io::ErrorKind::BrokenPipe.into()),
    )
    .await
    .unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::BrokenPipe);
    assert!(
        matches!(&dialogue(&fixture.tape())[0], Message::User { content } if content == "Inspect")
    );
    assert_eq!(provider.requests.lock().unwrap().len(), 2);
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
            json!({"type":"tool_called", "tool_call_id":"r", "name":"read"}),
            json!({"type":"tool_called", "tool_call_id":"b", "name":"read_batch"}),
            json!({"type":"tool_called", "tool_call_id":"s", "name":"shell"}),
            json!({"type":"tool_finished", "tool_call_id":"r", "name":"read", "ok":true}),
            json!({"type":"tool_finished", "tool_call_id":"b", "name":"read_batch", "ok":true}),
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
            "web_search",
            "web_fetch",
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
        [
            json!({"type":"tool_called", "tool_call_id":"q", "name":"question"}),
            json!({"type":"tool_called", "tool_call_id":"r", "name":"read"}),
        ]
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
    let fixture = ResumeFixture::new();
    let answer = |text| FakeModel::new(vec![vec![Ok(response(text, FinishReason::Stop, vec![]))]]);
    let provider = answer("First answer");
    let outcome = execute_saved(&fixture.workspace, fixture.tape(), &provider, "First").await;
    assert!(matches!(outcome, Outcome::Completed { .. }));

    let provider = answer("Second answer");
    let outcome = execute_saved(&fixture.workspace, fixture.tape(), &provider, "Second").await;
    assert!(matches!(outcome, Outcome::Completed { .. }));
    let saved = dialogue(&fixture.tape());
    assert!(provider.requests.lock().unwrap()[0].messages == saved[..3]);
    assert_eq!(
        serde_json::to_value(&saved).unwrap(),
        json!([
            {"role":"user", "content":"First"},
            {"role":"assistant", "content":"First answer", "tool_calls":[]},
            {"role":"user", "content":"Second"},
            {"role":"assistant", "content":"Second answer", "tool_calls":[]}
        ]),
    );

    let provider = FakeModel::new(vec![vec![Err(ModelError::Network)]]);
    let outcome = execute_saved(&fixture.workspace, fixture.tape(), &provider, "Failed").await;
    assert!(matches!(
        outcome,
        Outcome::Failed {
            error: FailureCode::Model,
            ..
        }
    ));
    assert_prompt_saved(saved, &fixture.tape(), "Failed");
}

#[tokio::test]
async fn a_session_in_use_refuses_other_turns_before_contacting_the_model() {
    let fixture = ResumeFixture::new();
    let provider = FakeModel::new(vec![]);
    let in_use = |outcome: Outcome| {
        assert!(matches!(
            outcome,
            Outcome::Failed {
                error: FailureCode::Session,
                ..
            }
        ));
        assert_eq!(
            outcome.diagnostic(),
            Some("the session is in use by another client")
        );
        assert!(provider.requests.lock().unwrap().is_empty());
    };
    let other_client = fixture.tape();
    let owner = other_client.acquire().unwrap();
    in_use(execute_saved(&fixture.workspace, fixture.tape(), &provider, "Second").await);
    drop(owner);
    assert!(dialogue(&fixture.tape()).is_empty());

    fixture.ask().await;
    fixture.answer("Use A");
    let saved = dialogue(&fixture.tape());
    let owner = other_client.acquire().unwrap();
    in_use(fixture.resume(&provider).await);
    drop(owner);
    assert!(dialogue(&fixture.tape()) == saved);
}

#[tokio::test]
async fn saves_the_pending_question_and_earlier_tool_result_before_reporting_needs_input() {
    let fixture = ResumeFixture::new();
    std::fs::write(fixture.directory.path().join("notes.txt"), "notes").unwrap();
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
        (&fixture.workspace, None),
        (
            OneShot::Send {
                images: vec![],
                prompt: "Inspect".into(),
            },
            Some(fixture.tape()),
        ),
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

    let mut restored = fixture_session();
    let (_, checkpoint) =
        crate::execution::SessionLog::restore(fixture.tape(), &mut restored).unwrap();
    let checkpoint = checkpoint.unwrap();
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
            json!({"type":"tool_called", "tool_call_id":"read-first", "name":"read"}),
            json!({"type":"tool_called", "tool_call_id":"ask", "name":"question"}),
            json!({"type":"tool_called", "tool_call_id":"read-later", "name":"read"}),
            json!({"type":"tool_finished", "tool_call_id":"read-first", "name":"read", "ok":true}),
        ]
    );
    assert_eq!(checkpoint.question, question);
}

#[tokio::test]
async fn a_record_that_was_not_saved_fails_the_turn_without_a_question() {
    let fixture = ResumeFixture::new();
    refuse_records(fixture.directory.path(), "question_asked");
    let provider = FakeModel::new(vec![vec![Ok(response(
        "Need a decision",
        FinishReason::ToolCalls,
        vec![call(
            "ask",
            "question",
            json!({"question":"Private question"}),
        )],
    ))]]);
    let outcome = execute_saved(&fixture.workspace, fixture.tape(), &provider, "Second").await;
    assert!(matches!(
        outcome,
        Outcome::Failed {
            error: FailureCode::Session,
            ..
        }
    ));
    assert!(!outcome.diagnostic().unwrap().contains("Private question"));
    assert_eq!(provider.requests.lock().unwrap().len(), 1);
    let restored = fixture.tape().restore().unwrap();
    assert!(restored.question.is_none());
    assert!(
        matches!(&restored.history.messages[0], Message::User { content } if content == "Second")
    );
}

#[tokio::test]
async fn new_prompt_requires_and_preserves_the_saved_answer() {
    let fixture = ResumeFixture::new();
    fixture.ask().await;
    let saved = dialogue(&fixture.tape());
    let provider = FakeModel::new(vec![]);
    let outcome = execute_saved(&fixture.workspace, fixture.tape(), &provider, "New prompt").await;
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
    assert!(dialogue(&fixture.tape()) == saved);

    fixture.answer("Previous answer");
    let provider = FakeModel::new(vec![vec![Ok(response("Done", FinishReason::Stop, vec![]))]]);
    let outcome = execute_saved(&fixture.workspace, fixture.tape(), &provider, "New prompt").await;
    assert!(matches!(outcome, Outcome::Completed { .. }));
    let requests = provider.requests.lock().unwrap();
    assert!(matches!(
        requests[0].messages.as_slice(),
        [
            Message::User { .. },
            Message::Assistant(_),
            Message::Tool(answer),
            Message::Tool(_),
            Message::User { .. }
        ] if answer.content.contains("Previous answer")
    ));
}

#[tokio::test]
async fn restore_failure_is_a_session_outcome_without_the_saved_text() {
    let fixture = ResumeFixture::new();
    let provider = FakeModel::new(vec![vec![Ok(response("Done", FinishReason::Stop, vec![]))]]);
    execute_saved(&fixture.workspace, fixture.tape(), &provider, "First").await;
    crate::test_support::replace_payloads(
        fixture.directory.path(),
        "user_message",
        r#"{"private stored data":1}"#,
    );

    let provider = FakeModel::new(vec![]);
    let outcome = execute_saved(&fixture.workspace, fixture.tape(), &provider, "New prompt").await;
    assert!(matches!(
        outcome,
        Outcome::Failed {
            error: FailureCode::Session,
            ..
        }
    ));
    assert!(
        !outcome
            .diagnostic()
            .unwrap()
            .contains("private stored data")
    );
    assert!(provider.requests.lock().unwrap().is_empty());
}

struct ResumeFixture {
    directory: tempfile::TempDir,
    workspace: Workspace,
    root: WorkspaceRoot,
    id: SessionId,
}

impl ResumeFixture {
    fn new() -> Self {
        let directory = tempfile::tempdir().unwrap();
        Self {
            workspace: Workspace::new(directory.path()).unwrap(),
            root: WorkspaceRoot::new(directory.path()).unwrap(),
            id: SessionId::new("fixture").unwrap(),
            directory,
        }
    }

    fn saved(&self) -> crate::saved_sessions::SavedSessions {
        crate::saved_sessions::SavedSessions::new(
            self.directory.path(),
            crate::test_support::fixture_environment(self.directory.path()),
        )
        .unwrap()
    }

    async fn ask(&self) {
        let provider = FakeModel::new(vec![vec![Ok(response(
            "Need a decision",
            FinishReason::ToolCalls,
            vec![
                call("ask", "question", json!({"question":"Which?"})),
                call("read-later", "read", json!({"path":"notes.txt"})),
            ],
        ))]]);
        let outcome = execute_saved(&self.workspace, self.tape(), &provider, "Inspect").await;
        assert!(matches!(outcome, Outcome::NeedsInput { .. }));
    }

    fn answer(&self, answer: &str) {
        self.saved()
            .answer_text(&self.id, QuestionId(1), answer)
            .unwrap();
    }

    async fn resume(&self, provider: &FakeModel) -> Outcome {
        execute(
            fixture_session(),
            provider,
            (&self.workspace, None),
            (OneShot::Resume, Some(self.tape())),
            &CancellationToken::new(),
            |_| Ok(()),
        )
        .await
        .unwrap()
    }

    /// The session's tape over a connection of its own, as another client.
    fn tape(&self) -> SessionTape {
        fixture_tape(self.directory.path())
    }

    fn actions(&self) -> Vec<crate::session_store::ExternalAction> {
        self.saved().external_actions(&self.id).unwrap()
    }
}

#[tokio::test]
async fn project_memory_is_scoped_request_context_for_run_and_resume() {
    use crate::memory::{MemoryId, MemoryScope, ScopeId};

    let fixture = ResumeFixture::new();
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
    let outcome = execute_saved(&fixture.workspace, fixture.tape(), &provider, "Inspect").await;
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
    assert!(dialogue(&fixture.tape()).len() == 4);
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
    let fixture = ResumeFixture::new();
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
    let outcome = execute_saved(&fixture.workspace, fixture.tape(), &provider, "Inspect").await;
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

    assert_eq!(dialogue(&fixture.tape()).len(), 4);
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
        (
            OneShot::Send {
                images: vec![],
                prompt: "Inspect".into(),
            },
            None,
        ),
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
    let fixture = ResumeFixture::new();
    let provider = FakeModel::new(vec![vec![Ok(response("Done", FinishReason::Stop, vec![]))]]);
    let outcome = execute_saved(&fixture.workspace, fixture.tape(), &provider, "First").await;
    assert!(matches!(outcome, Outcome::Completed { .. }));

    for event in [
        None,
        Some(response("New answer", FinishReason::Stop, vec![])),
        Some(response(
            "Need a decision",
            FinishReason::ToolCalls,
            vec![call("ask", "question", json!({"question":"Which?"}))],
        )),
    ] {
        let saved = dialogue(&fixture.tape());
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
            (
                OneShot::Send {
                    images: vec![],
                    prompt: "Second".into(),
                },
                Some(fixture.tape()),
            ),
            &cancellation,
            |_| Ok(()),
        )
        .await
        .unwrap();

        assert_cancelled(&outcome);
        assert_eq!(provider.requests.lock().unwrap().len(), expected_requests);
        if expected_requests == 0 {
            assert!(dialogue(&fixture.tape()) == saved);
        } else {
            // An answer that arrived before the turn noticed the cancellation
            // stays in the dialogue; its question does not wait for anyone.
            let current = dialogue(&fixture.tape());
            assert!(current.starts_with(&saved));
            assert!(
                matches!(&current[saved.len()], Message::User { content } if content == "Second")
            );
            assert!(fixture.tape().restore().unwrap().question.is_none());
        }
    }
    let provider = FakeModel::new(vec![]);
    assert!(matches!(
        fixture.resume(&provider).await,
        Outcome::Failed {
            error: FailureCode::Session,
            ..
        }
    ));
    assert!(provider.requests.lock().unwrap().is_empty());
}

#[tokio::test]
async fn interrupted_headless_request_restores_tool_results_without_replaying() {
    struct InterruptedModel {
        requests: Mutex<Vec<ModelRequest>>,
        at_second_request: Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
    }
    impl ModelProvider for InterruptedModel {
        fn stream(&self, request: ModelRequest, _: CancellationToken) -> ModelStream {
            let mut requests = self.requests.lock().unwrap();
            requests.push(request);
            if requests.len() == 1 {
                return Box::pin(stream::iter([Ok(response(
                    "Read the notes",
                    FinishReason::ToolCalls,
                    vec![call("read-once", "read", json!({"path":"notes.txt"}))],
                ))]));
            }
            self.at_second_request
                .lock()
                .unwrap()
                .take()
                .unwrap()
                .send(())
                .unwrap();
            Box::pin(
                stream::iter([Ok(ModelEvent::TextDelta("Partial reply".into()))])
                    .chain(stream::pending()),
            )
        }
    }

    let fixture = ResumeFixture::new();
    let notes = fixture.directory.path().join("notes.txt");
    fs::write(&notes, "Original notes").unwrap();
    let (started, started_rx) = tokio::sync::oneshot::channel();
    let interrupted = InterruptedModel {
        requests: Mutex::new(vec![]),
        at_second_request: Mutex::new(Some(started)),
    };
    {
        let token = CancellationToken::new();
        let run = execute(
            fixture_session(),
            &interrupted,
            (&fixture.workspace, None),
            (
                OneShot::Send {
                    images: vec![],
                    prompt: "Inspect".into(),
                },
                Some(fixture.tape()),
            ),
            &token,
            |_| Ok(()),
        );
        tokio::select! {
            biased;
            result = run => panic!("interrupted turn finished early: {result:?}"),
            started = started_rx => started.unwrap(),
        }
        // Drop the one-shot future as a process exit would: do not cancel it.
    }
    let attempts = fixture.actions();
    assert_eq!(
        attempts.last().unwrap().status,
        crate::ExternalActionStatus::OutcomeUnknown
    );
    fs::remove_file(notes).unwrap();

    let provider = FakeModel::new(vec![vec![Ok(response("Done", FinishReason::Stop, vec![]))]]);
    let outcome = fixture.resume(&provider).await;
    assert!(
        matches!(outcome, Outcome::Completed { ref result, .. } if result.as_deref() == Some("Done"))
    );
    let requests = provider.requests.lock().unwrap();
    assert_eq!(requests.len(), 1);
    let before = interrupted.requests.lock().unwrap();
    assert!(requests[0].messages == before[1].messages);
    assert!(requests[0].messages.iter().any(|message| matches!(
        message, Message::Tool(result) if result.tool_call_id == "read-once" && result.content.contains("Original notes")
    )));
    assert!(
        matches!(dialogue(&fixture.tape()).last(), Some(Message::Assistant(message)) if message.content.as_deref() == Some("Done"))
    );
}

#[tokio::test]
async fn interrupted_headless_request_refuses_to_resume_with_uncertain_external_effect() {
    use crate::{ExternalActionKind, execution::SessionLog};
    use agentor_protocol::{CommandExecution, ResumePoint};

    let fixture = ResumeFixture::new();
    let mut session = fixture_session();
    let (mut log, _) = SessionLog::restore(fixture.tape(), &mut session).unwrap();
    let actions = log.external_actions(&session, None, None);
    let actions = log.begin_turn(actions, None, true).unwrap().unwrap();
    log.user_message("Inspect", &[]).unwrap();
    let _effect = actions
        .begin(ExternalActionKind::Exec, CommandExecution::Foreground, None)
        .unwrap();
    log.step_started(|| ResumePoint {
        model: session.model().into(),
        policy: format!("{:?}", tools::read_only_policy()),
        assignment: false,
        skill: None,
    })
    .unwrap();
    log.leave_turn();
    assert!(fixture.tape().restore().unwrap().resume.is_some());

    let provider = FakeModel::new(vec![]);
    assert!(matches!(
        fixture.resume(&provider).await,
        Outcome::Failed {
            error: FailureCode::Session,
            ..
        }
    ));
    assert!(provider.requests.lock().unwrap().is_empty());
    assert_eq!(fixture.actions().len(), 2);
}

#[tokio::test]
async fn live_continuation_excludes_competitors_but_interrupted_attempt_accepts_new_message() {
    use crate::saved_sessions::{ExternalActionKind, ExternalActionStatus};
    let fixture = ResumeFixture::new();
    fixture.ask().await;
    fixture.answer("yes");
    let mut session = fixture_session();
    let (mut log, checkpoint) =
        crate::execution::SessionLog::restore(fixture.tape(), &mut session).unwrap();
    let question = checkpoint.unwrap().question.id;
    log.claim().unwrap();
    let actions = log.external_actions(&session, None, None);
    log.begin_turn(actions, Some(question), false).unwrap();
    let id = log.attempt().unwrap();
    let provider = std::sync::Arc::new(FakeModel::new(vec![vec![Ok(response(
        "Done",
        FinishReason::Stop,
        vec![],
    ))]]));
    assert_eq!(
        fixture.resume(&provider).await.diagnostic(),
        Some("the session is in use by another client")
    );
    // The client is gone without an outcome.
    drop(log);
    let handle = crate::SessionHandle::from_parts(
        fixture_session(),
        provider.clone(),
        fixture.workspace.clone(),
        crate::tools::read_only_policy(),
        crate::tools::Editing::default(),
        Some(fixture.tape()),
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
    let records = fixture.actions();
    let [record] = records
        .iter()
        .filter(|record| record.number() == id && record.kind == ExternalActionKind::ContinueTurn)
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
    let fixture = ResumeFixture::new();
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
        (OneShot::Resume, Some(fixture.tape())),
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
    let records = fixture.actions();
    assert_eq!(
        records.last().unwrap().status,
        ExternalActionStatus::EffectsUnconfirmed
    );
    // The model has already acted on the answer, so the question is closed. The
    // finished batch was handed to the model and stays in the dialogue; that
    // the turn's effects are unconfirmed stays with the attempt.
    let provider = FakeModel::new(vec![vec![Ok(response("Done", FinishReason::Stop, vec![]))]]);
    assert_eq!(
        fixture.resume(&provider).await.diagnostic(),
        Some("saved session has no question or safely resumable model checkpoint")
    );
    assert!(provider.requests.lock().unwrap().is_empty());
    assert!(matches!(
        execute_saved(&fixture.workspace, fixture.tape(), &provider, "Go on").await,
        Outcome::Completed { .. }
    ));
    let requests = provider.requests.lock().unwrap();
    let results: Vec<_> = requests[0]
        .messages
        .iter()
        .filter_map(|message| match message {
            Message::Tool(result) => Some(result.tool_call_id.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(results, ["ask", "read-later", "read-after-answer"]);
    // Replayed work would ask the provider for the same call again.
    assert_eq!(requests.len(), 1);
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

    let fixture = ResumeFixture::new();
    fixture.ask().await;
    fixture.answer("");
    let saved = dialogue(&fixture.tape());
    let cancellation = CancellationToken::new();
    let (started, request_token) = oneshot::channel();
    let provider = PendingModel(Mutex::new(Some(started)));
    let (outcome, ()) = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        tokio::join!(
            execute(
                fixture_session(),
                &provider,
                (&fixture.workspace, None),
                (OneShot::Resume, Some(fixture.tape())),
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
    assert!(dialogue(&fixture.tape()) == saved);

    let provider = FakeModel::new(vec![vec![Ok(response("Done", FinishReason::Stop, vec![]))]]);
    let outcome = fixture.resume(&provider).await;
    assert!(matches!(outcome, Outcome::Completed { .. }));
}

#[tokio::test]
async fn resume_does_not_create_a_missing_session() {
    let directory = tempfile::tempdir().unwrap();
    let environment = crate::test_support::fixture_environment(directory.path());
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
            session: Some(SavedSession {
                environment: environment.clone(),
                id,
            }),
        },
        Command::Resume,
        &CancellationToken::new(),
        |_| panic!("unexpected progress"),
    )
    .await
    .unwrap();
    assert!(matches!(
        outcome,
        Outcome::Failed {
            error: FailureCode::Session,
            ..
        }
    ));
    let root = WorkspaceRoot::new(directory.path()).unwrap();
    let (_, sessions) = project_data::sessions(&environment, root.as_path()).unwrap();
    assert!(sessions.is_empty());
}

#[tokio::test]
async fn resume_applies_the_saved_answer_and_interrupts_later_calls_without_a_new_prompt() {
    let fixture = ResumeFixture::new();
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
    let original = dialogue(&fixture.tape());
    let outcome = fixture.resume(&provider).await;
    assert!(matches!(
        outcome,
        Outcome::Failed {
            error: FailureCode::Session,
            ..
        }
    ));
    assert!(dialogue(&fixture.tape()) == original);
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

    assert!(dialogue(&fixture.tape()).len() == 5);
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
    let fixture = ResumeFixture::new();
    fixture.ask().await;
    fixture.answer("");
    let original = dialogue(&fixture.tape());
    let provider = FakeModel::new(vec![vec![Err(ModelError::Network)]]);
    let outcome = fixture.resume(&provider).await;
    assert!(matches!(
        outcome,
        Outcome::Failed {
            error: FailureCode::Model,
            ..
        }
    ));
    assert!(dialogue(&fixture.tape()) == original);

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
    let (_, checkpoint) =
        crate::execution::SessionLog::restore(fixture.tape(), &mut restored).unwrap();
    let checkpoint = checkpoint.unwrap();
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
