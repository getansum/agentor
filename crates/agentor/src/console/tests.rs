use std::{
    io::Cursor,
    path::PathBuf,
    sync::Arc,
    sync::atomic::{AtomicUsize, Ordering},
};

use agentor_core::{
    DeletionPolicy, GoalRevision, GoalStatus, PermissionMode, PermissionPolicy, Session,
    WorkspaceTrust,
};
use agentor_model::{
    AssistantMessage, FinishReason, Message, ModelError, ModelEvent, ModelProvider, ModelRequest,
    ModelResponse, ModelStream, ToolCall,
};
use agentor_runtime::CancellationToken;
use agentor_workspace::WorkspaceRoot;
use futures_util::{StreamExt, stream};
use serde_json::{Value, json};

use super::*;
use crate::{journal::Journal, tools};

pub(super) struct NoModel;

#[tokio::test]
async fn idle_wakeup_prefers_buffered_input_over_automatic_continuation() {
    struct Keys(Option<PromptLine>);
    impl PromptInput for Keys {
        fn read_prompt(&mut self, _: &mut impl Write, _: &str, _: bool) -> io::Result<PromptLine> {
            panic!("idle wakeup must not block")
        }

        fn poll_chat_prompt(
            &mut self,
            _: &mut impl Write,
            _: &str,
        ) -> io::Result<Option<PromptLine>> {
            Ok(self.0.take())
        }
    }
    let mut keys = Keys(None);
    let line = poll_until_wakeup(&mut keys, &mut io::sink(), "> ", async {})
        .await
        .unwrap();
    assert!(line.is_none());
    keys.0 = Some(PromptLine::Submitted("/stop wake".into()));
    let line = poll_until_wakeup(&mut keys, &mut io::sink(), "> ", async {})
        .await
        .unwrap();
    assert!(matches!(line, Some(PromptLine::Submitted(text)) if text == "/stop wake"));
}

#[tokio::test]
async fn busy_input_steers_after_tools_then_runs_independent_work() {
    use agentor_tui::TurnAction;
    struct Provider {
        ready: Arc<tokio::sync::Notify>,
        step: AtomicUsize,
    }
    impl ModelProvider for Provider {
        fn stream(&self, request: ModelRequest, _: CancellationToken) -> ModelStream {
            let step = self.step.fetch_add(1, Ordering::Relaxed);
            let ready = self.ready.clone();
            Box::pin(stream::once(async move {
                let mut calls = Vec::new();
                match step {
                    0 => {
                        ready.notified().await;
                        calls.push(ToolCall {
                            id: "read".into(),
                            name: "read".into(),
                            arguments: serde_json::from_value(json!({"path":"missing.txt"}))
                                .unwrap(),
                        });
                    }
                    1 => assert!(
                        matches!(request.messages.as_slice(), [Message::User {content}, Message::Assistant(_), Message::Tool(_), Message::Steering {content: a}, Message::Steering {content: b}] if content == "start" && a == "first" && b == "second")
                    ),
                    2 => assert!(
                        matches!(request.messages.last(), Some(Message::User{content}) if content == "later")
                    ),
                    _ => panic!("duplicate request"),
                }
                Ok(ModelEvent::Completed(ModelResponse {
                    message: AssistantMessage {
                        content: calls.is_empty().then(|| "done".into()),
                        tool_calls: calls,
                    },
                    finish_reason: if step == 0 {
                        FinishReason::ToolCalls
                    } else {
                        FinishReason::Stop
                    },
                    usage: None,
                }))
            }))
        }
    }
    struct Keys(Arc<Provider>, usize, bool);
    impl PromptInput for Keys {
        fn is_interactive(&self) -> bool {
            true
        }
        fn read_prompt(&mut self, _: &mut impl Write, _: &str, _: bool) -> io::Result<PromptLine> {
            if std::mem::replace(&mut self.2, true) {
                Ok(PromptLine::Eof)
            } else {
                Ok(PromptLine::Submitted("start\n".into()))
            }
        }
        fn poll_turn_action(&mut self) -> io::Result<Option<TurnAction>> {
            if self.0.step.load(Ordering::Relaxed) != 1 {
                return Ok(None);
            }
            self.1 += 1;
            Ok(match self.1 {
                1 => Some(TurnAction::Submit("/next later".into())),
                2 => Some(TurnAction::Submit("/tasks".into())),
                3 => Some(TurnAction::Submit("first".into())),
                4 => Some(TurnAction::Submit("/context".into())),
                5 => Some(TurnAction::Submit("second".into())),
                _ => {
                    self.0.ready.notify_one();
                    None
                }
            })
        }
    }
    let dir = tempfile::tempdir().unwrap();
    let workspace = Workspace::new(dir.path()).unwrap();
    let provider = Arc::new(Provider {
        ready: Arc::default(),
        step: AtomicUsize::new(0),
    });
    let session = handle_fixture(
        Session::new("fixture".into(), String::new(), vec![]),
        provider.clone(),
        &workspace,
    );
    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        run_session(
            session.clone(),
            &workspace,
            "fixture",
            Keys(provider.clone(), 0, false),
            io::sink(),
            None,
        ),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(provider.step.load(Ordering::Relaxed), 3);
    assert!(session.pending_input().snapshot().1.is_empty());
}

#[tokio::test]
async fn interactive_restart_shows_recent_dialogue_and_edit_without_running_it() {
    struct Terminal;
    impl PromptInput for Terminal {
        fn is_interactive(&self) -> bool {
            true
        }
        fn read_prompt(&mut self, _: &mut impl Write, _: &str, _: bool) -> io::Result<PromptLine> {
            Ok(PromptLine::Eof)
        }
    }
    let directory = tempfile::tempdir().unwrap();
    let workspace = Workspace::new(directory.path()).unwrap();
    let mut session = Session::new("fixture".into(), String::new(), vec![]);
    session.restore_history(serde_json::from_value(json!([
        {"role":"user","content":"Проверь очередь"},
        {"role":"assistant","content":"Нашёл ошибку"},
        {"role":"user","content":"продолжай"},
        {"role":"assistant","content":null,"tool_calls":[{"id":"t","name":"edit","arguments":{"path":"queue.rs","text":"private replacement"}}]},
        {"role":"tool","tool_call_id":"t","content":"{\"status\":\"edited\",\"text\":\"private result\"}"}
    ])).unwrap()).unwrap();
    let mut output = Vec::new();
    run(
        session,
        Arc::new(NoModel),
        &workspace,
        Terminal,
        &mut output,
        None,
    )
    .await
    .unwrap();
    let text = String::from_utf8(output).unwrap();
    let positions = [
        "Resumed conversation",
        "Проверь очередь",
        "Нашёл ошибку",
        "продолжай",
        "edit  queue.rs · Done",
    ]
    .map(|part| {
        text.find(part)
            .unwrap_or_else(|| panic!("missing {part}: {text}"))
    });
    assert!(positions.windows(2).all(|pair| pair[0] < pair[1]));
    assert_eq!(text.matches("queue.rs").count(), 1);
    assert!(!text.contains("private"));
}

impl ModelProvider for NoModel {
    fn stream(&self, _: ModelRequest, _: CancellationToken) -> ModelStream {
        panic!("this command must not request the model");
    }
}

pub(super) fn handle_fixture(
    session: Session,
    provider: Arc<dyn ModelProvider>,
    workspace: &Workspace,
) -> SessionHandle {
    SessionHandle::from_parts(
        session,
        provider,
        workspace.clone(),
        tools::read_only_policy(),
        tools::Editing::default(),
        None,
        None,
    )
    .unwrap()
}

pub(super) async fn run(
    session: Session,
    provider: Arc<dyn ModelProvider>,
    workspace: &Workspace,
    input: impl PromptInput,
    output: impl Write + Send,
    journal: Option<Journal>,
) -> Result<(), Box<dyn Error>> {
    run_with_policy(
        session,
        provider,
        workspace,
        (input, output),
        (journal, None),
        tools::read_only_policy(),
    )
    .await
}

pub(super) async fn run_with_policy(
    session: Session,
    provider: Arc<dyn ModelProvider>,
    workspace: &Workspace,
    (input, output): (impl PromptInput, impl Write + Send),
    (journal, history): (Option<Journal>, Option<FileHistory>),
    policy: PermissionPolicy,
) -> Result<(), Box<dyn Error>> {
    let model = session.model().to_owned();
    let session = SessionHandle::from_parts(
        session,
        provider,
        workspace.clone(),
        policy,
        tools::Editing::default(),
        journal,
        history,
    )?;
    run_session(session, workspace, &model, input, output, None).await
}

#[tokio::test]
async fn mode_changes_both_the_catalog_and_dispatch_between_turns() {
    struct ModeFixture;

    impl ModelProvider for ModeFixture {
        fn stream(&self, request: ModelRequest, _: CancellationToken) -> ModelStream {
            let prompt = request
                .messages
                .iter()
                .rev()
                .find_map(|message| match message {
                    Message::User { content } => Some(content.as_str()),
                    _ => None,
                });
            let writable = prompt == Some("Create allowed");
            assert!(writable || prompt == Some("Create denied"));
            assert_eq!(
                request.tools.iter().any(|tool| tool.name == "write"),
                writable
            );
            let (tool_calls, finish_reason) = if let Some(Message::Tool(result)) =
                request.messages.last()
            {
                let data: Value = serde_json::from_str(&result.content).unwrap();
                assert_eq!(data.get("error").is_none(), writable);
                (vec![], FinishReason::Stop)
            } else {
                let path = if writable {
                    "allowed.txt"
                } else {
                    "denied.txt"
                };
                let call = ToolCall {
                    id: path.into(),
                    name: "write".into(),
                    arguments: serde_json::from_value(json!({"path":path, "text":"test"})).unwrap(),
                };
                (vec![call], FinishReason::ToolCalls)
            };
            Box::pin(stream::iter([Ok(ModelEvent::Completed(ModelResponse {
                message: AssistantMessage {
                    content: None,
                    tool_calls,
                },
                finish_reason,
                usage: None,
            }))]))
        }
    }

    let directory = tempfile::tempdir().unwrap();
    let workspace = Workspace::new(directory.path()).unwrap();
    let mut output = Vec::new();
    run(
        Session::new(
            "fixture".into(),
            "instructions".into(),
            tools::definitions().unwrap(),
        ),
        Arc::new(ModeFixture),
        &workspace,
        Cursor::new(
            "/mdoe\n/mode read-write\nCreate allowed\n/mode read-only\nCreate denied\n/exit\n",
        ),
        &mut output,
        None,
    )
    .await
    .unwrap();
    let output = String::from_utf8(output).unwrap();
    assert!(output.contains("Unknown command /mdoe. Use /help."));
    assert!(output.contains("write: +1/-0"), "{output}");
    assert!(output.contains("write: permission denied"));
    assert!(directory.path().join("allowed.txt").is_file());
    assert!(!directory.path().join("denied.txt").exists());
}

#[tokio::test]
async fn persists_console_goal_transitions_across_restarts_without_calling_the_model() {
    for (command, status, confirmation) in [
        ("/goal-complete", GoalStatus::Completed, "Goal completed."),
        ("/goal-cancel", GoalStatus::Cancelled, "Goal cancelled."),
    ] {
        let directory = tempfile::tempdir().unwrap();
        let root = WorkspaceRoot::new(directory.path()).unwrap();
        let workspace = Workspace::new(&root).unwrap();
        let database = directory.path().join("sessions.sqlite3");
        let open_journal = || Journal::open(database.clone(), "fixture", root.clone()).unwrap();
        let new_session = || Session::new("fixture".into(), "instructions".into(), vec![]);
        let provider = Arc::new(Fixture::default());

        let mut output = Vec::new();
        run(
            new_session(),
            provider.clone(),
            &workspace,
            Cursor::new(format!("/goal Inspect files\n{command}\n/exit\n")),
            &mut output,
            Some(open_journal()),
        )
        .await
        .unwrap();
        assert!(String::from_utf8(output).unwrap().contains(confirmation));

        let journal = open_journal();
        let mut restored = new_session();
        assert!(journal.restore(&mut restored).unwrap().is_none());
        let closed = restored.goal().unwrap().snapshot();
        assert_eq!(closed.status, status);
        assert_eq!(closed.revision, GoalRevision(2));
        assert_eq!(closed.spec.outcome, "Inspect files");

        let mut output = Vec::new();
        run(
            new_session(),
            provider.clone(),
            &workspace,
            Cursor::new(format!("{command}\n/goal\n/exit\n")),
            &mut output,
            Some(open_journal()),
        )
        .await
        .unwrap();
        let output = String::from_utf8(output).unwrap();
        assert!(output.contains(&format!("found {status:?}")));
        assert!(output.contains(&format!("(revision 2, {status:?}): Inspect files")));
        assert!(!output.contains(confirmation));

        let mut restored = new_session();
        assert!(open_journal().restore(&mut restored).unwrap().is_none());
        assert_eq!(restored.goal().unwrap().snapshot(), closed);
        assert!(restored.history().unwrap().is_empty());
        assert_eq!(provider.requests.load(Ordering::Relaxed), 0);
    }
}

#[tokio::test]
async fn saves_consecutive_console_turns_without_overwriting_a_concurrent_save() {
    struct ConcurrentSave {
        database: PathBuf,
        root: WorkspaceRoot,
    }

    impl ModelProvider for ConcurrentSave {
        fn stream(&self, request: ModelRequest, _: CancellationToken) -> ModelStream {
            let database = self.database.clone();
            let root = self.root.clone();
            Box::pin(stream::once(async move {
                let [history @ .., Message::User { content }] = request.messages.as_slice() else {
                    panic!("expected a console prompt");
                };
                if content == "Third" {
                    // Commit through a second connection before the console receives its answer.
                    let mut journal = Journal::open(database, "fixture", root).unwrap();
                    let mut session = Session::new("fixture".into(), "instructions".into(), vec![]);
                    assert!(journal.restore(&mut session).unwrap().is_none());
                    assert_eq!(history.len(), 4);
                    assert_eq!(
                        serde_json::to_value(session.history().unwrap()).unwrap(),
                        serde_json::to_value(&request.messages).unwrap(),
                    );
                    session
                        .restore_history(vec![
                            Message::User {
                                content: "Competing prompt".into(),
                            },
                            Message::Assistant(AssistantMessage {
                                content: Some("Competing answer".into()),
                                tool_calls: vec![],
                            }),
                        ])
                        .unwrap();
                    journal.save(&session).unwrap();
                }
                Ok(ModelEvent::Completed(ModelResponse {
                    message: AssistantMessage {
                        content: Some(format!("Answer to {content}")),
                        tool_calls: vec![],
                    },
                    finish_reason: FinishReason::Stop,
                    usage: None,
                }))
            }))
        }
    }

    let directory = tempfile::tempdir().unwrap();
    let root = WorkspaceRoot::new(directory.path()).unwrap();
    let workspace = Workspace::new(&root).unwrap();
    let database = directory.path().join("sessions.sqlite3");
    let journal = Journal::open(database.clone(), "fixture", root.clone()).unwrap();
    let new_session = || Session::new("fixture".into(), "instructions".into(), vec![]);
    let error = run(
        new_session(),
        Arc::new(ConcurrentSave {
            database: database.clone(),
            root: root.clone(),
        }),
        &workspace,
        Cursor::new("First\nSecond\nThird\n/exit\n"),
        Vec::new(),
        Some(journal),
    )
    .await
    .unwrap_err();
    assert_eq!(error.to_string(), "saved session changed while running");

    let mut restored = new_session();
    let journal = Journal::open(database, "fixture", root).unwrap();
    assert!(journal.restore(&mut restored).unwrap().is_none());
    assert_eq!(
        serde_json::to_value(restored.history().unwrap()).unwrap(),
        json!([
            {"role": "user", "content": "Competing prompt"},
            {"role": "assistant", "content": "Competing answer", "tool_calls": []}
        ]),
    );
}

#[tokio::test]
async fn shows_one_workflow_step_through_the_console() {
    let directory = tempfile::tempdir().unwrap();
    std::fs::write(
        directory.path().join("local workflow.toml"),
        "[workflow]\nname = 'local'\n[[steps]]\nid = 'first'\nagent = 'reader'\nprompt = 'private prompt'\n",
    )
    .unwrap();
    let workspace = Workspace::new(directory.path()).unwrap();
    let provider = Arc::new(Fixture::default());
    let mut output = Vec::new();
    run(
        Session::new("fixture".into(), "instructions".into(), vec![]),
        provider.clone(),
        &workspace,
        Cursor::new("/help extra\n/help\n/exec\n/shell\n/project-map\n/diff\n/history\n/undo\n/redo\n/restore\n/undo-preview\n/workflow-run open local workflow.toml\n/workflow-run step first\n/exit\n"),
        &mut output,
        None,
    )
    .await
    .unwrap();
    assert_eq!(provider.requests.load(Ordering::Relaxed), 0);
    let output = String::from_utf8(output).unwrap();
    assert!(output.contains("first: Ready"));
    assert!(output.contains("Usage: /help"));
    assert!(output.contains("/turn list"));
    assert!(!output.contains("/workflow-run step <id>"));
    assert!(!output.contains("/exec ["));
    for command in [
        "exec",
        "shell",
        "project-map",
        "diff",
        "history",
        "undo",
        "redo",
        "restore",
        "undo-preview",
    ] {
        assert!(output.contains(&format!("Unknown command /{command}.")));
    }
    assert!(!output.contains("private prompt"));
}

#[tokio::test]
async fn saves_and_reloads_a_manual_workflow_without_executing_it() {
    let directory = tempfile::tempdir().unwrap();
    std::fs::write(directory.path().join("workflow.toml"),
        "[workflow]\nname = 'local'\n[[steps]]\nid = 'first'\nagent = 'reader'\nprompt = 'private prompt'\n").unwrap();
    let workspace = Workspace::new(directory.path()).unwrap();
    let provider = Arc::new(Fixture::default());
    let policy = PermissionPolicy::new(
        PermissionMode::ReadWrite,
        DeletionPolicy::Deny,
        WorkspaceTrust::Undecided,
    );
    let mut output = Vec::new();
    run_with_policy(
        Session::new("fixture".into(), "instructions".into(), vec![]),
        provider.clone(),
        &workspace,
        (
            Cursor::new(concat!(
                "/workflow-run open workflow.toml\n/workflow-run start first\n",
                "/workflow-run save state file.json\n/workflow-run close --discard\n",
                "/workflow-run load state file.json\n/workflow-run step first\n/exit\n",
            )),
            &mut output,
        ),
        (None, None),
        policy,
    )
    .await
    .unwrap();
    assert_eq!(provider.requests.load(Ordering::Relaxed), 0);
    let output = String::from_utf8(output).unwrap();
    assert!(output.contains("Manual workflow run saved."));
    let (_, after_load) = output.split_once("Manual workflow run loaded.").unwrap();
    assert!(after_load.contains("first: Running"));
    assert!(!output.contains("private prompt"));
}

#[tokio::test]
async fn checks_a_workflow_in_the_background_and_displays_its_saved_result() {
    let directory = tempfile::tempdir().unwrap();
    std::fs::write(
        directory.path().join("local workflow.toml"),
        "[workflow]\nname = 'local'\n[[steps]]\nid = 'first'\nagent = 'reader'\nprompt = 'private prompt'\n",
    ).unwrap();
    let workspace = Workspace::new(directory.path()).unwrap();
    let provider = Arc::new(Fixture::default());
    let mut output = Vec::new();
    run(
        Session::new("fixture".into(), "instructions".into(), vec![]),
        provider.clone(),
        &workspace,
        Cursor::new(concat!(
            "/workflow-check local workflow.toml\n",
            "/wait-any #0\n/wait-all #0 #0\n/wait #0\n/tasks\n/stop 0\n/exit\n",
        )),
        &mut output,
        None,
    )
    .await
    .unwrap();
    assert_eq!(provider.requests.load(Ordering::Relaxed), 0);
    let output = String::from_utf8(output).unwrap();
    assert!(output.contains("Workflow check #0 ·"));
    assert_eq!(output.matches("Workflow check #0:").count(), 3);
    assert_eq!(output.matches("Initially ready: [\"first\"]").count(), 4);
    assert!(output.contains("#0 · user · Completed"));
    assert!(output.contains("Task is already finished"));
    assert!(!output.contains("private prompt"));
}

#[tokio::test]
async fn reads_a_background_answer_without_adding_it_to_the_conversation() {
    #[derive(Default)]
    struct Answer {
        background_started: Arc<tokio::sync::Notify>,
        foreground_answered: Arc<tokio::sync::Notify>,
    }

    impl ModelProvider for Answer {
        fn stream(&self, request: ModelRequest, _: CancellationToken) -> ModelStream {
            assert!(request.tools.is_empty());
            let [Message::User { content }] = request.messages.as_slice() else {
                panic!("expected one user message");
            };
            let background_started = Arc::clone(&self.background_started);
            let foreground_answered = Arc::clone(&self.foreground_answered);
            let content = content.clone();
            Box::pin(
                stream::once(async move {
                    match content.as_str() {
                        "Background question" => {
                            background_started.notify_one();
                            foreground_answered.notified().await;
                            "Background answer"
                        }
                        "Foreground question" => {
                            background_started.notified().await;
                            foreground_answered.notify_one();
                            "Foreground answer"
                        }
                        _ => panic!("unexpected prompt"),
                    }
                })
                .flat_map(|answer| {
                    stream::iter([
                        Ok(ModelEvent::TextDelta(answer.into())),
                        Ok(ModelEvent::Completed(ModelResponse {
                            message: AssistantMessage {
                                content: Some(answer.into()),
                                tool_calls: vec![],
                            },
                            finish_reason: FinishReason::Stop,
                            usage: None,
                        })),
                    ])
                }),
            )
        }
    }

    let directory = tempfile::tempdir().unwrap();
    let root = WorkspaceRoot::new(directory.path()).unwrap();
    let workspace = Workspace::new(&root).unwrap();
    let open_journal = || {
        Journal::open(
            directory.path().join("sessions.sqlite3"),
            "fixture",
            root.clone(),
        )
        .unwrap()
    };
    let new_session = || Session::new("fixture".into(), "instructions".into(), vec![]);
    let mut output = Vec::new();
    let console = run(
        new_session(),
        Arc::new(Answer::default()),
        &workspace,
        Cursor::new(concat!(
            "/ask-start Background question\n",
            "Foreground question\n",
            "/ask-wait 0\n/ask-wait 0\n/exit\n",
        )),
        &mut output,
        Some(open_journal()),
    );
    tokio::time::timeout(std::time::Duration::from_secs(5), console)
        .await
        .unwrap()
        .unwrap();

    let output = String::from_utf8(output).unwrap();
    let (_, after_foreground) = output.split_once("Foreground answer").unwrap();
    assert_eq!(after_foreground.matches("Background answer").count(), 2);

    let mut restored = new_session();
    assert!(open_journal().restore(&mut restored).unwrap().is_none());
    let [Message::User { content }, Message::Assistant(answer)] = restored.history().unwrap()
    else {
        panic!("expected only the foreground turn");
    };
    assert_eq!(content, "Foreground question");
    assert_eq!(answer.content.as_deref(), Some("Foreground answer"));
}

#[tokio::test]
async fn accepts_a_new_message_after_an_unfinished_model_request() {
    struct FailsOnce(AtomicUsize);

    impl ModelProvider for FailsOnce {
        fn stream(&self, request: ModelRequest, _: CancellationToken) -> ModelStream {
            if self.0.fetch_add(1, Ordering::Relaxed) == 0 {
                return Box::pin(stream::iter([Err(ModelError::Network)]));
            }
            assert!(
                matches!(&request.messages[..], [Message::User { content: first }, Message::User { content }] if first == "First" && content == "Second")
            );
            Box::pin(stream::iter([Ok(ModelEvent::Completed(ModelResponse {
                message: AssistantMessage {
                    content: Some("done".into()),
                    tool_calls: vec![],
                },
                finish_reason: FinishReason::Stop,
                usage: None,
            }))]))
        }
    }

    let directory = tempfile::tempdir().unwrap();
    let workspace = Workspace::new(directory.path()).unwrap();
    let provider = Arc::new(FailsOnce(AtomicUsize::new(0)));
    let mut output = Vec::new();
    run(
        Session::new("fixture".into(), "instructions".into(), vec![]),
        provider.clone(),
        &workspace,
        Cursor::new("/context\nFirst\nSecond\n/context\n/exit\n"),
        &mut output,
        None,
    )
    .await
    .unwrap();
    assert_eq!(provider.0.load(Ordering::Relaxed), 2);
    let output = String::from_utf8(output).unwrap();
    assert!(output.contains("model connection failed"));
    assert!(output.contains("No model request assembled"));
    assert!(output.contains("Previous turns: 1 included, 0 omitted"));
    assert!(output.contains("Estimated input (JSON bytes)"));
}

#[tokio::test]
async fn interrupt_cancels_the_model_and_leaves_the_console_session_reusable() {
    struct Interruptible {
        started: tokio::sync::Notify,
        requests: AtomicUsize,
    }

    impl ModelProvider for Interruptible {
        fn stream(&self, request: ModelRequest, token: CancellationToken) -> ModelStream {
            if self.requests.fetch_add(1, Ordering::Relaxed) == 0 {
                self.started.notify_one();
                return Box::pin(stream::once(async move {
                    token.cancelled().await;
                    Err(ModelError::Cancelled)
                }));
            }
            assert!(
                matches!(&request.messages[..], [Message::User { content: first }, Message::User { content }] if first == "Interrupt" && content == "Retry")
            );
            Box::pin(stream::iter([Ok(ModelEvent::Completed(ModelResponse {
                message: AssistantMessage {
                    content: Some("Recovered".into()),
                    tool_calls: vec![],
                },
                finish_reason: FinishReason::Stop,
                usage: None,
            }))]))
        }
    }

    let directory = tempfile::tempdir().unwrap();
    let workspace = Workspace::new(directory.path()).unwrap();
    let provider = Arc::new(Interruptible {
        started: tokio::sync::Notify::new(),
        requests: AtomicUsize::new(0),
    });
    let session = handle_fixture(
        Session::new("fixture".into(), String::new(), vec![]),
        provider.clone(),
        &workspace,
    );
    let outcome = foreground_turn::drive(
        &session,
        &mut Some(
            foreground_turn::Live::start(&session, SessionCommand::Send("Interrupt".into()))
                .unwrap(),
        ),
        &mut io::empty(),
        &mut TerminalRenderer::new(io::sink()),
        async {
            provider.started.notified().await;
            Ok(())
        },
    )
    .await
    .unwrap();
    assert!(matches!(
        outcome,
        foreground_turn::Outcome::Finished {
            result: Err(RuntimeError::Cancelled),
            interrupted: true,
        }
    ));
    assert_eq!(session.phase(), SessionPhase::Idle);
    assert!(
        matches!(&session.snapshot().messages[..], [agentor_protocol::DialogueMessage::User(text)] if text == "Interrupt")
    );

    run_session(
        session,
        &workspace,
        "fixture",
        Cursor::new("Retry\n/exit\n"),
        io::sink(),
        None,
    )
    .await
    .unwrap();
    assert_eq!(provider.requests.load(Ordering::Relaxed), 2);
}

#[derive(Default)]
struct Fixture {
    requests: AtomicUsize,
    restart: bool,
}

impl ModelProvider for Fixture {
    fn stream(&self, request: ModelRequest, _: CancellationToken) -> ModelStream {
        let step = self.requests.fetch_add(1, Ordering::Relaxed);
        let (text, calls, finish_reason) = if step == 0 {
            assert!(
                matches!(&request.messages[..], [Message::User { content }] if content == "Inspect")
            );
            let read = ToolCall {
                id: "r".into(),
                name: "read_batch".into(),
                arguments: serde_json::from_value(json!({"paths":["missing.txt", "notes.txt"]}))
                    .unwrap(),
            };
            let ask = ToolCall {
                id: "q".into(),
                name: "question".into(),
                arguments: serde_json::from_value(json!({
                    "question":"Which option?", "options":[{"id":"keep","label":"Keep"}]
                }))
                .unwrap(),
            };
            let mut calls = vec![read, ask];
            if self.restart {
                calls.push(ToolCall {
                    id: "w".into(),
                    name: "write".into(),
                    arguments: serde_json::from_value(json!({"path":"new.txt", "text":"new"}))
                        .unwrap(),
                });
            }
            ("Checking", calls, FinishReason::ToolCalls)
        } else {
            let [
                Message::User { .. },
                Message::Assistant(_),
                Message::Tool(read),
                Message::Tool(answer),
                tail @ ..,
            ] = &request.messages[..]
            else {
                panic!("expected the original tool results");
            };
            assert_eq!(read.tool_call_id, "r");
            assert_eq!(answer.tool_call_id, "q");
            let read: Value = serde_json::from_str(&read.content).unwrap();
            assert_eq!(read["results"][0]["path"], "missing.txt");
            assert!(read["results"][0]["error"].is_string());
            assert_eq!(
                read["results"][1],
                json!({"path":"notes.txt", "result":{
                    "lines":[{"number":1, "text":"notes", "truncated":false}], "next_line":null
                }})
            );
            assert_eq!(
                serde_json::from_str::<Value>(&answer.content).unwrap()["selected"],
                json!(["keep"])
            );
            if self.restart {
                let [Message::Tool(write)] = tail else {
                    panic!("expected a result for the interrupted write");
                };
                assert_eq!(write.tool_call_id, "w");
                assert_eq!(
                    serde_json::from_str::<Value>(&write.content).unwrap(),
                    json!({"error":"interrupted"})
                );
                if step == 1 {
                    return Box::pin(stream::iter([Err(ModelError::Network)]));
                }
            } else {
                assert!(tail.is_empty());
            }
            ("Complete", Vec::new(), FinishReason::Stop)
        };
        Box::pin(stream::iter([
            Ok(ModelEvent::TextDelta(text.into())),
            Ok(ModelEvent::Completed(ModelResponse {
                message: AssistantMessage {
                    content: Some(text.into()),
                    tool_calls: calls,
                },
                finish_reason,
                usage: None,
            })),
        ]))
    }
}

#[tokio::test]
async fn reads_a_batch_and_continues_the_same_turn_after_a_question() {
    let directory = tempfile::tempdir().unwrap();
    std::fs::write(directory.path().join("notes.txt"), "notes").unwrap();
    let workspace = Workspace::new(directory.path()).unwrap();
    let provider = Arc::new(Fixture::default());
    let session = Session::new(
        "fixture".into(),
        "inspect files".into(),
        tools::definitions().unwrap(),
    );
    let mut output = Vec::new();
    let database = directory.path().join("sessions.sqlite3");
    let root = WorkspaceRoot::new(directory.path()).unwrap();
    let journal = Journal::open(database.clone(), "fixture", root.clone()).unwrap();
    let history_path = directory.path().join("history.sqlite");
    let history_id = agentor_storage::HistoryWorkspaceId::new("fixture").unwrap();
    let file_history = FileHistory::open(
        &history_path,
        directory.path().join("versions.sqlite"),
        history_id.clone(),
    )
    .unwrap();
    run_with_policy(
        session,
        provider.clone(),
        &workspace,
        (Cursor::new("Inspect\n9\n1\n/exit\n"), &mut output),
        (Some(journal), Some(file_history)),
        tools::read_only_policy(),
    )
    .await
    .unwrap();
    assert_eq!(provider.requests.load(Ordering::Relaxed), 2);
    let output = String::from_utf8(output).unwrap();
    assert!(output.contains("Checking\n  read_batch …\n  read_batch: done\n  question …"));
    assert!(output.contains("No option with that number"));
    assert!(output.contains("Complete"));
    assert_eq!(
        std::fs::read(directory.path().join("notes.txt")).unwrap(),
        b"notes"
    );
    let history = agentor_storage::FileHistoryStore::open(history_path).unwrap();
    assert!(
        history
            .history(
                &history_id,
                &agentor_storage::HistoryPath::new("notes.txt").unwrap()
            )
            .unwrap()
            .is_empty()
    );
    let journal = Journal::open(database.clone(), "fixture", root.clone()).unwrap();
    let mut restored = Session::new("fixture".into(), "inspect files".into(), Vec::new());
    assert!(journal.restore(&mut restored).unwrap().is_none());
    assert!(matches!(
        restored.history().unwrap(),
        [
            Message::User { .. },
            Message::Assistant(_),
            Message::Tool(_),
            Message::Tool(_),
            Message::Assistant(_)
        ]
    ));
    let other_directory = tempfile::tempdir().unwrap();
    let other_root = WorkspaceRoot::new(other_directory.path()).unwrap();
    let other = Journal::open(database, "fixture", other_root).unwrap();
    assert!(other.restore(&mut restored).is_err());
}

#[tokio::test]
async fn resumes_an_open_question_and_persists_the_answer_without_replaying_tools() {
    let directory = tempfile::tempdir().unwrap();
    let notes = directory.path().join("notes.txt");
    std::fs::write(&notes, "notes").unwrap();
    let root = WorkspaceRoot::new(directory.path()).unwrap();
    let workspace = Workspace::new(&root).unwrap();
    let database = directory.path().join("sessions.sqlite3");
    let policy = PermissionPolicy::new(
        PermissionMode::ReadWrite,
        DeletionPolicy::Deny,
        WorkspaceTrust::Undecided,
    );
    let provider = Arc::new(Fixture {
        restart: true,
        ..Fixture::default()
    });

    for (index, input) in ["Inspect\n", "1\n", "/exit\n", "/continue\n/exit\n"]
        .into_iter()
        .enumerate()
    {
        let journal = Journal::open(database.clone(), "fixture", root.clone()).unwrap();
        let session = Session::new(
            "fixture".into(),
            "inspect files".into(),
            tools::definitions_for(policy, agentor_config::EditFormat::Exact).unwrap(),
        );
        let mut output = Vec::new();
        let outcome = run_with_policy(
            session,
            provider.clone(),
            &workspace,
            (Cursor::new(input), &mut output),
            (Some(journal), None),
            policy,
        )
        .await;
        let output = String::from_utf8(output).unwrap();
        assert_eq!(
            provider.requests.load(Ordering::Relaxed),
            [1, 2, 2, 3][index]
        );
        assert!(!directory.path().join("new.txt").exists());
        match index {
            0 => {
                outcome.unwrap();
                assert!(output.contains("Which option?"));
                std::fs::write(&notes, "changed after the checkpoint").unwrap();
            }
            1 => {
                assert_eq!(outcome.unwrap_err().to_string(), "model connection failed");
                assert!(output.contains("Which option?"));
            }
            2 => {
                outcome.unwrap();
                assert!(!output.contains("Complete"));
            }
            _ => {
                outcome.unwrap();
                assert!(!output.contains("Which option?"));
                assert!(output.contains("Complete"));
            }
        }
    }
}

#[test]
fn restores_a_version_one_snapshot() {
    let directory = tempfile::tempdir().unwrap();
    let database = directory.path().join("sessions.sqlite3");
    let root = WorkspaceRoot::new(directory.path()).unwrap();
    let mut store = agentor_storage::SessionStore::open(&database).unwrap();
    let messages = json!([
        {"role":"user", "content":"Inspect"},
        {"role":"assistant", "content":"Complete", "tool_calls":[]}
    ]);
    store
        .save(
            &agentor_storage::SessionId::new("fixture").unwrap(),
            &agentor_storage::SessionPayload {
                version: 1,
                bytes: serde_json::to_vec(&json!({"root":root.as_path(), "messages":messages}))
                    .unwrap(),
            },
        )
        .unwrap();
    drop(store);

    let journal = Journal::open(database, "fixture", root).unwrap();
    let mut session = Session::new("fixture".into(), "inspect files".into(), Vec::new());
    assert!(journal.restore(&mut session).unwrap().is_none());
    assert_eq!(
        serde_json::to_value(session.history().unwrap()).unwrap(),
        messages
    );
}
