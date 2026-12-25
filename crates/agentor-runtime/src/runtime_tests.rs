use std::collections::VecDeque;
use std::time::Duration;

use agentor_model::{
    AssistantMessage, FinishReason, Message, ModelEvent, ModelRequest, ModelResponse, ModelStream,
    ToolCall,
};
use agentor_protocol::{DialogueMessage, QuestionAnswer, QuestionId, TaskProjection, TaskState};
use agentor_workspace::WorkspaceRoot;

use super::*;

struct Script(Mutex<VecDeque<ModelResponse>>);

#[tokio::test]
async fn wakeup_after_background_process_is_once_and_preserves_assignment()
-> Result<(), Box<dyn std::error::Error>> {
    use serde_json::json;
    let dir = tempfile::tempdir()?;
    let root = WorkspaceRoot::new(dir.path())?;
    let script = if cfg!(windows) {
        "while (!(Test-Path release)) { Start-Sleep -Milliseconds 20 }; exit 7"
    } else {
        "while [ ! -f release ]; do sleep 0.02; done; exit 7"
    };
    let provider = Arc::new(Script(Mutex::new(VecDeque::from([
        goal_call("start", json!({"action":"start","outcome":"Build"})),
        model_tool("build", "shell", json!({"script":script,"background":true})),
        model_tool(
            "yield",
            "session_yield",
            json!({"process_id":0,"reason":"Review build"}),
        ),
        goal_call(
            "blocked",
            json!({"action":"blocked","id":1,"revision":1,"evidence":"Build failed; user input needed"}),
        ),
        reply(),
    ]))));
    let session = open_with_provider(&root, provider.clone(), None);
    session.set_permission_mode(agentor_core::PermissionMode::Bypass)?;
    session.enable_wakeup()?;
    session.send_message("Build".into())?.wait().await?;
    assert_eq!(session.phase(), SessionPhase::Idle);
    assert_eq!(session.pending_wakeup(), Some(0));
    assert_eq!(provider.0.lock().unwrap().len(), 2);
    assert!(matches!(
        session.try_submit_wakeup(),
        Err(RuntimeError::Busy)
    ));
    std::fs::write(dir.path().join("release"), "")?;
    tokio::time::timeout(Duration::from_secs(10), session.wait_wakeup()).await?;
    // The resumed model reports a blocker. The original gate must still
    // intercept its final response, rather than declare the assignment done.
    assert!(matches!(
        session.try_submit_wakeup()?.wait().await,
        Err(RuntimeError::Session(SessionError::IncompleteAssignment(_)))
    ));
    assert!(session.try_submit_wakeup().is_err());
    assert!(provider.0.lock().unwrap().is_empty());
    let goal = session.goal()?.unwrap();
    assert_eq!(goal.status, goal::GoalStatus::Active);
    assert!(goal.assignment.is_some());
    assert_eq!(
        session
            .snapshot()
            .messages
            .iter()
            .filter(|m| matches!(m, DialogueMessage::User(_)))
            .count(),
        1
    );
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn wakeup_monitor_before_exit() -> Result<(), Box<dyn std::error::Error>> {
    use serde_json::json;
    let dir = tempfile::tempdir()?;
    let root = WorkspaceRoot::new(dir.path())?;
    let script = "while [ ! -f release ]; do sleep 0.02; done; printf 'Listening' >&2; sleep 0.05; printf ' now' >&2; exec sleep 30";
    let session = open_with_provider(
        &root,
        Arc::new(Script(Mutex::new(VecDeque::from([
            model_tool("run", "shell", json!({"script":script,"background":true})),
            model_tool(
                "watch",
                "session_yield",
                json!({"process_id":0,"monitor":"Listening now","reason":"Check server"}),
            ),
            reply(),
        ])))),
        None,
    );
    session.set_permission_mode(agentor_core::PermissionMode::Bypass)?;
    session.enable_wakeup()?;
    session.send_message("Serve".into())?.wait().await?;
    let tasks = session.list_tasks()?;
    let monitor = tasks
        .iter()
        .find(|t| t.key.task_type() == TaskType::Wakeup)
        .unwrap();
    assert!(monitor.info.initiator.contains("Monitor"));
    let process = tasks
        .iter()
        .find(|t| t.key.task_type() == TaskType::Process)
        .unwrap();
    std::fs::write(dir.path().join("release"), "")?;
    tokio::time::timeout(Duration::from_secs(5), session.wait_wakeup()).await?;
    session.try_submit_wakeup()?.wait().await?;
    assert!(session.try_submit_wakeup().is_err());
    let tasks = session.list_tasks()?;
    session.cancel_task(process.key)?;
    assert!(
        tasks
            .iter()
            .any(|t| t.key == process.key && t.status == agentor_tasks::TaskStatus::Running)
    );
    assert!(
        tasks
            .iter()
            .any(|t| t.key == monitor.key && t.status == agentor_tasks::TaskStatus::Completed)
    );
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn wakeup_timer_is_one_shot_and_cancellable() -> Result<(), Box<dyn std::error::Error>> {
    let dir = tempfile::tempdir()?;
    let root = WorkspaceRoot::new(dir.path())?;
    let timer = |id| {
        model_tool(
            id,
            "session_yield",
            serde_json::json!({"seconds":60,"reason":"Check CI"}),
        )
    };
    let session = open_with_provider(
        &root,
        Arc::new(Script(Mutex::new(VecDeque::from([
            timer("first"),
            reply(),
            timer("second"),
        ])))),
        None,
    );
    session.enable_wakeup()?;
    session.send_message("Watch CI".into())?.wait().await?;
    let first = session.pending_wakeup().unwrap();
    assert_eq!(session.phase(), SessionPhase::Idle);
    assert!(
        tokio::time::timeout(Duration::from_secs(20), session.wait_wakeup())
            .await
            .is_err()
    );
    assert!(matches!(
        session.try_submit_wakeup(),
        Err(RuntimeError::Busy)
    ));
    tokio::time::timeout(Duration::from_secs(41), session.wait_wakeup()).await?;
    session.try_submit_wakeup()?.wait().await?;
    assert!(session.try_submit_wakeup().is_err());
    session.send_message("Watch again".into())?.wait().await?;
    assert_ne!(session.pending_wakeup().unwrap(), first);
    let timer = session
        .list_tasks()?
        .into_iter()
        .find(|t| {
            t.key.task_type() == TaskType::Wakeup && t.status == agentor_tasks::TaskStatus::Running
        })
        .unwrap();
    assert!(timer.info.initiator.contains("Check CI"));
    assert_eq!(
        session.process_label(timer.key.identity()),
        Some(timer.info.initiator.clone())
    );
    session.cancel_task(timer.key)?;
    assert!(session.pending_wakeup().is_none());
    assert_eq!(
        session
            .list_tasks()?
            .iter()
            .find(|task| task.key == timer.key)
            .unwrap()
            .status,
        agentor_tasks::TaskStatus::Cancelled
    );
    tokio::time::advance(Duration::from_secs(61)).await;
    assert!(session.try_submit_wakeup().is_err());
    Ok(())
}

#[test]
fn text_delta_snapshots_share_committed_dialogue() {
    let messages = Arc::new(vec![DialogueMessage::User("long history".into()); 10_000]);
    let view = View::new(
        SessionSnapshot {
            instance_id: SessionInstanceId(1),
            session_id: None,
            agent_id: None,
            tasks: vec![],
            active_command: None,
            queued_commands: vec![],
            revision: 0,
            phase: SessionPhase::Running,
            messages: messages.clone(),
            partial_answer: String::new(),
            active_tool: None,
        },
        None,
    );
    let before = view.snapshot.borrow().clone();
    for text in ["До", "После"] {
        view.progress(&Progress::TextDelta(text));
        let next = view.snapshot.borrow().clone();
        assert!(Arc::ptr_eq(&before.messages, &next.messages));
    }
    let streaming = view.snapshot.borrow().clone();
    assert_eq!(streaming.partial_answer, "ДоПосле");
    assert_eq!(streaming.revision, before.revision + 2);
    view.publish(SessionEventKind::Completed, |snapshot| {
        Arc::make_mut(&mut snapshot.messages).push(DialogueMessage::Agent(std::mem::take(
            &mut snapshot.partial_answer,
        )));
    });
    assert_eq!(streaming.messages.len(), 10_000);
    assert_eq!(view.snapshot.borrow().messages.len(), 10_001);
}

#[cfg(any(windows, unix))]
#[tokio::test(start_paused = true)]
async fn supervisor_gives_the_model_a_live_decision_before_the_command_deadline()
-> Result<(), Box<dyn std::error::Error>> {
    use serde_json::{Value, json};
    struct Reviewer(Mutex<usize>);
    impl ModelProvider for Reviewer {
        fn stream(&self, request: ModelRequest, _: CancellationToken) -> ModelStream {
            let mut step = self.0.lock().unwrap();
            let result = |id: &str| -> Value {
                request
                    .messages
                    .iter()
                    .find_map(|m| match m {
                        Message::Tool(t) if t.tool_call_id == id => {
                            serde_json::from_str(&t.content).ok()
                        }
                        _ => None,
                    })
                    .unwrap()
            };
            let response = match *step {
                0 => model_tool(
                    "start",
                    "shell",
                    json!({"script": if cfg!(windows) { "Start-Sleep 30" } else { "sleep 30" }, "background":true}),
                ),
                1 => model_tool(
                    "blocked",
                    "process_wait",
                    json!({"id":result("start")["id"]}),
                ),
                2 => {
                    let event = result("blocked");
                    assert_eq!(event["notice"]["event"], "review_progress");
                    assert_eq!(event["cancelled"], false);
                    model_tool(
                        "inspect",
                        "process_output",
                        json!({"id":event["notice"]["output"]["process_id"]}),
                    )
                }
                3 => {
                    let report = result("inspect");
                    assert!(request.tools.iter().any(|tool| tool.name == "process_stop"));
                    assert_eq!(report["status"], "running");
                    assert!(report["progress"]["unchanged_s"].as_u64().unwrap() >= 120);
                    model_tool("stop", "process_stop", json!({"id":report["id"]}))
                }
                4 => {
                    assert_eq!(result("stop")["requested"], true);
                    reply()
                }
                _ => panic!("unexpected retry"),
            };
            *step += 1;
            Box::pin(futures_util::stream::iter([Ok(ModelEvent::Completed(
                response,
            ))]))
        }
    }
    let dir = tempfile::tempdir()?;
    let root = WorkspaceRoot::new(dir.path())?;
    let provider = Arc::new(Reviewer(Mutex::new(0)));
    let session = open_with_provider(&root, provider.clone(), None);
    session.set_permission_mode(agentor_core::PermissionMode::Bypass)?;
    session.send_message("diagnose".into())?.wait().await?;
    tokio::time::resume();
    let key = session.task_key(TaskType::Process, 0)?.unwrap();
    tokio::time::timeout(Duration::from_secs(8), session.wait_process(key)).await??;
    assert_eq!(*provider.0.lock().unwrap(), 5);
    assert!(session.operations().is_empty());
    Ok(())
}

#[tokio::test]
async fn supervisor_yields_on_team_mail_and_steering_without_consuming_or_stopping_work()
-> Result<(), Box<dyn std::error::Error>> {
    use crate::team::{AgentInstanceId, DirectMessage};
    use agentor_tasks::{TaskInfo, TaskKind, TaskOutcome};
    use serde_json::json;
    let dir = tempfile::tempdir()?;
    let root = WorkspaceRoot::new(dir.path())?;
    let session = open(
        &root,
        &dir.path().join("sessions.db"),
        [
            model_tool("wait1", "process_wait", json!({"id":0})),
            model_tool("wait2", "process_wait", json!({"id":0})),
            reply(),
        ]
        .into(),
    );
    session.set_permission_mode(agentor_core::PermissionMode::Bypass)?;
    session.create_team("team", None, None, None)?;
    let team = session.coordination().team();
    let worker = AgentInstanceId("w".into());
    team.add_member(worker.clone())?;
    let registry = session
        .inner
        .state
        .try_lock()?
        .as_ref()
        .unwrap()
        .dispatcher
        .process_registry();
    let (finish, finished) = tokio::sync::oneshot::channel();
    let process = registry.spawn(
        TaskInfo {
            initiator: "cargo test -p agentor-desktop".into(),
            owner: TaskOwner::Runtime,
            parent: None,
            workspace: dir.path().into(),
            kind: TaskKind::Process,
        },
        |_| async move {
            finished.await.unwrap();
            TaskOutcome::Completed(json!({"exit_code":0}))
        },
    );
    let mut events = session.subscribe();
    let turn = session.send_message("start".into())?;
    for expected in ["wait1", "wait2"] {
        loop {
            let event = tokio::time::timeout(Duration::from_secs(5), events.recv()).await??;
            if let SessionEventKind::ToolStarted(tool) = event.kind {
                assert_eq!(tool.id, expected);
                break;
            }
        }
        assert!(
            session
                .operations()
                .iter()
                .any(|op| matches!(op.state, crate::OperationState::Waiting(_)))
        );
        if expected == "wait1" {
            session
                .pending_input()
                .push(crate::InputKind::Next, "later".into())?;
            session.pending_input().pause(true);
            session
                .pending_input()
                .push(crate::InputKind::Steer, "inspect".into())?;
            team.send(DirectMessage {
                from: worker.clone(),
                to: team.shared_team()?.coordinator().clone(),
                body: "ready".into(),
            })?;
        } else {
            session.pending_input().pause(false);
        }
    }
    tokio::time::timeout(Duration::from_secs(5), turn.wait()).await??;
    let snapshot = session.snapshot();
    assert_eq!(
        snapshot
            .messages
            .iter()
            .filter(|m| matches!(m, DialogueMessage::User(v) if v=="inspect"))
            .count(),
        1
    );
    assert_eq!(session.pending_input().snapshot().1[0].text, "later");
    assert_eq!(
        team.shared_team()?
            .unread(team.shared_team()?.coordinator())?,
        1
    );
    assert!(process.snapshot().outcome.is_none());
    let process_id = session
        .task_key(crate::tasks::TaskType::Process, process.id().0)?
        .unwrap()
        .identity();
    assert_eq!(
        session.process_label(process_id).as_deref(),
        Some("cargo test -p agentor-desktop")
    );
    finish.send(()).unwrap();
    assert!(matches!(
        process.wait().await.as_ref(),
        TaskOutcome::Completed(_)
    ));
    let state = session.inner.state.try_lock()?;
    let history = state.as_ref().unwrap().session.history()?;
    let reasons: Vec<_> = history
        .iter()
        .filter_map(|m| match m {
            Message::Tool(t) => Some(
                serde_json::from_str::<serde_json::Value>(&t.content).unwrap()["notice"]["event"]
                    .clone(),
            ),
            _ => None,
        })
        .collect();
    assert_eq!(reasons, [json!("team_mail"), json!("guidance")]);
    Ok(())
}

#[tokio::test]
async fn rejected_follow_up_keeps_identity_and_admitted_follow_up_confirms_it()
-> Result<(), Box<dyn std::error::Error>> {
    let dir = tempfile::tempdir()?;
    let root = WorkspaceRoot::new(dir.path())?;
    let database = dir.path().join("session.db");
    let session = open(&root, &database, [question(), reply(), reply()].into());
    let waiting = session.send_message("ask".into())?.wait().await?;
    let CommandResult::WaitingForAnswer(question) = waiting else {
        panic!("expected pending question");
    };
    let queue = session.pending_input();
    let id = queue.push(crate::InputKind::Next, "follow-up".into())?;
    assert_eq!(queue.take_next()?.unwrap().id, id);
    assert!(matches!(
        session.try_submit_pending(id),
        Err(RuntimeError::WaitingForAnswer)
    ));
    assert!(queue.snapshot().0);
    assert_eq!(queue.snapshot().1[0].id, id);
    assert!(queue.unconfirmed().is_empty());

    session
        .answer_question(AnswerQuestion {
            question_id: question.id,
            answer: QuestionAnswer::Text("yes".into()),
        })?
        .wait()
        .await?;
    queue.pause(false);
    assert_eq!(queue.take_next()?.unwrap().id, id);
    session.try_submit_pending(id)?.wait().await?;
    assert!(queue.unconfirmed().is_empty());
    let reopened = open(&root, &database, VecDeque::new());
    assert!(
        reopened
            .snapshot()
            .messages
            .iter()
            .any(|message| matches!(message, DialogueMessage::User(text) if text == "follow-up"))
    );
    Ok(())
}

#[cfg(any(windows, unix))]
#[tokio::test]
async fn background_shell_is_observable_by_owner_and_model()
-> Result<(), Box<dyn std::error::Error>> {
    struct Processes(Mutex<Vec<ModelRequest>>);
    impl ModelProvider for Processes {
        fn stream(&self, request: ModelRequest, _: CancellationToken) -> ModelStream {
            let mut requests = self.0.lock().unwrap();
            requests.push(request);
            let response = if requests.len() == 1 {
                let mut response = question();
                let call = &mut response.message.tool_calls[0];
                call.name = "shell".into();
                call.arguments = serde_json::from_value(
                    serde_json::json!({"script":"exit 7","background":true}),
                )
                .unwrap();
                response
            } else {
                reply()
            };
            Box::pin(futures_util::stream::iter([Ok(ModelEvent::Completed(
                response,
            ))]))
        }
    }
    let dir = tempfile::tempdir()?;
    let root = WorkspaceRoot::new(dir.path())?;
    let provider = Arc::new(Processes(Mutex::default()));
    let session = open_with_provider(&root, provider.clone(), None);
    session.set_permission_mode(agentor_core::PermissionMode::Bypass)?;
    let mut events = session.subscribe();
    session.send_message("start".into())?.wait().await?;
    let key = session.task_key(TaskType::Process, 0)?.unwrap();
    let outcome = session.wait_process(key).await?.unwrap();
    assert!(matches!(&*outcome, crate::tasks::TaskOutcome::Failed(data) if data["exit_code"]==7));
    let mut states = vec![];
    while states.last() != Some(&TaskState::Failed) {
        let event = tokio::time::timeout(Duration::from_secs(5), events.recv()).await??;
        if let SessionEventKind::TaskUpdated(task) = event.kind
            && task.id == key.identity()
        {
            states.push(task.status);
        }
    }
    assert_eq!(
        states,
        [TaskState::Queued, TaskState::Running, TaskState::Failed]
    );
    session.send_message("check".into())?.wait().await?;
    let requests = provider.0.lock().unwrap();
    assert!(requests[2].messages.iter().any(|m| matches!(m,
        Message::Assistant(AssistantMessage { content: Some(content), .. }) if content.starts_with("Background processes:") && content.contains("\"exit_code\":7") && content.contains("\"success\":false"))));
    Ok(())
}

impl ModelProvider for Script {
    fn stream(&self, _: ModelRequest, _: CancellationToken) -> ModelStream {
        let response = self.0.lock().unwrap().pop_front().unwrap();
        let delta = response.message.content.clone().map(ModelEvent::TextDelta);
        Box::pin(futures_util::stream::iter(
            delta
                .into_iter()
                .chain([ModelEvent::Completed(response)])
                .map(Ok),
        ))
    }
}

fn question() -> ModelResponse {
    ModelResponse {
        message: AssistantMessage {
            content: None,
            tool_calls: vec![ToolCall {
                id: "ask".into(),
                name: "question".into(),
                arguments: [("question".into(), "Continue?".into())]
                    .into_iter()
                    .collect(),
            }],
        },
        finish_reason: FinishReason::ToolCalls,
        usage: None,
    }
}

#[tokio::test]
async fn task_outcome_is_recorded_before_the_terminal_update()
-> Result<(), Box<dyn std::error::Error>> {
    use crate::saved_sessions::{ExternalActionKind, ExternalActionStatus, SavedSessions};
    let dir = tempfile::tempdir()?;
    let root = WorkspaceRoot::new(dir.path())?;
    let database = dir.path().join("sessions.db");
    let session = open(&root, &database, VecDeque::new());
    let mut events = session.subscribe();
    session.start_workflow_check("missing.toml".into())?;
    loop {
        let (_, projection) = task_event(&mut events).await;
        if projection.status.is_terminal() {
            break;
        }
    }
    let actions =
        SavedSessions::new(dir.path(), database)?.external_actions(&SessionId::new("fixture")?)?;
    let [action] = actions.as_slice() else {
        panic!("expected one action: {actions:?}");
    };
    assert_eq!(action.kind, ExternalActionKind::WorkflowCheck);
    assert_eq!(action.status, ExternalActionStatus::Failed);
    Ok(())
}

fn reply() -> ModelResponse {
    ModelResponse {
        message: AssistantMessage {
            content: Some("Done".into()),
            tool_calls: Vec::new(),
        },
        finish_reason: FinishReason::Stop,
        usage: None,
    }
}

fn model_tool(id: &str, name: &str, args: serde_json::Value) -> ModelResponse {
    ModelResponse {
        message: AssistantMessage {
            content: None,
            tool_calls: vec![ToolCall {
                id: id.into(),
                name: name.into(),
                arguments: args.as_object().unwrap().clone(),
            }],
        },
        finish_reason: FinishReason::ToolCalls,
        usage: None,
    }
}

#[cfg(unix)]
#[tokio::test]
async fn p1_acceptance_retains_constraints_current_file_and_unresolved_check()
-> Result<(), Box<dyn std::error::Error>> {
    use serde_json::{Value, json};
    const RULE: &str = "Modify only fixture.txt; do not report the check as passing.";
    const FAILURE: &str = "P1_CHECK_UNRESOLVED";

    #[derive(Default)]
    struct Acceptance {
        steps: Mutex<usize>,
        summaries: Mutex<usize>,
    }

    impl ModelProvider for Acceptance {
        fn stream(&self, request: ModelRequest, _: CancellationToken) -> ModelStream {
            let response = if request.tools.is_empty() {
                assert!(
                    request
                        .instructions
                        .as_deref()
                        .is_some_and(|s| s.contains("handoff"))
                );
                assert!(
                    serde_json::to_string(&request.messages)
                        .unwrap()
                        .contains(RULE)
                );
                *self.summaries.lock().unwrap() += 1;
                ModelResponse {
                    message: AssistantMessage {
                        content: Some(format!("Original constraint: {RULE}")),
                        tool_calls: vec![],
                    },
                    finish_reason: FinishReason::Stop,
                    usage: None,
                }
            } else {
                let mut steps = self.steps.lock().unwrap();
                let find = |id| {
                    request
                        .messages
                        .iter()
                        .find_map(|m| match m {
                            Message::Tool(result) if result.tool_call_id == id => {
                                Some(result.content.as_str())
                            }
                            _ => None,
                        })
                        .expect("tool result in projected request")
                };
                let offered = |name| {
                    assert!(
                        request.tools.iter().any(|t| t.name == name),
                        "missing schema {name}"
                    )
                };
                let history = serde_json::to_string(&request.messages).unwrap();
                assert!(history.contains("Summary of earlier conversation:"));
                assert!(history.contains(RULE));
                assert!(!history.contains("OBSOLETE_P1_PADDING"));
                let edit = |id, old, new| {
                    offered("edit");
                    model_tool(
                        id,
                        "edit",
                        json!({"path":"fixture.txt","changes":[{"old":old,"new":new}]}),
                    )
                };
                let read = |id| {
                    offered("read");
                    model_tool(id, "read", json!({"path":"fixture.txt"}))
                };
                let response = match *steps {
                    0 => {
                        assert!(!request.tools.iter().any(|tool| tool.name == "process_wait"));
                        read("old")
                    }
                    1 => {
                        assert!(find("old").contains("version-alpha"));
                        edit("first-edit", "version-alpha", "version-beta")
                    }
                    2 => read("middle"),
                    3 => {
                        assert!(find("old").starts_with("Historical read"));
                        assert!(find("middle").contains("version-beta"));
                        edit("second-edit", "version-beta", "version-gamma")
                    }
                    4 => read("current"),
                    5 => {
                        assert!(find("old").starts_with("Historical read"));
                        assert!(find("middle").starts_with("Historical read"));
                        assert!(!find("current").starts_with("Historical read"));
                        assert!(find("current").contains("version-gamma"));
                        offered("shell");
                        model_tool(
                            "check",
                            "shell",
                            json!({"script":format!("printf '%s\\n' {FAILURE} >&2; exit 7"),"background":true}),
                        )
                    }
                    6 => {
                        offered("process_wait");
                        let check: Value = serde_json::from_str(find("check")).unwrap();
                        model_tool("wait", "process_wait", json!({"id":check["id"]}))
                    }
                    7 | 8 => {
                        let check = find("wait");
                        assert!(check.contains(FAILURE));
                        if let Ok(data) = serde_json::from_str::<Value>(check) {
                            assert_eq!(data["exit_code"], 7);
                        } else {
                            assert!(check.lines().any(|line| line == "exit_code: 7"));
                        }
                        assert!(find("current").contains("version-gamma"));
                        assert!(!find("current").starts_with("Historical read"));
                        let mut result = reply();
                        result.message.content =
                            Some(format!("Two edits applied; check still failing: {FAILURE}"));
                        result
                    }
                    _ => panic!("unexpected provider request"),
                };
                *steps += 1;
                response
            };
            Box::pin(futures_util::stream::iter([Ok(ModelEvent::Completed(
                response,
            ))]))
        }
    }

    let dir = tempfile::tempdir()?;
    let root = WorkspaceRoot::new(dir.path())?;
    let file = dir.path().join("fixture.txt");
    std::fs::write(&file, "version-alpha\n")?;
    let provider = Arc::new(Acceptance::default());
    let policy = tools::read_only_policy();
    let editing = Editing::default();
    let mut session = Session::new(
        "p1-fixture".into(),
        "Verify every change.".into(),
        crate::test_support::definitions_for(policy, editing.format)?,
    )
    .with_model_limits(
        std::num::NonZeroU32::new(16_384),
        std::num::NonZeroU32::new(512),
    );
    session.restore_history(vec![
        Message::User {
            content: RULE.into(),
        },
        Message::Assistant(AssistantMessage {
            content: Some("OBSOLETE_P1_PADDING ".repeat(3_500)),
            tool_calls: vec![],
        }),
    ])?;
    let handle = SessionHandle::from_parts(
        session,
        provider.clone(),
        Workspace::new(&root)?,
        policy,
        editing,
        None,
        None,
    )?;
    handle.set_permission_mode(agentor_core::PermissionMode::Bypass)?;
    handle
        .send_message("Read and apply the two requested versions, then verify.".into())?
        .wait()
        .await?;
    handle
        .send_message("What is the current version and what remains unresolved?".into())?
        .wait()
        .await?;
    assert_eq!(*provider.steps.lock().unwrap(), 9);
    // One installed summary can require multiple provider requests for chunks.
    assert!(*provider.summaries.lock().unwrap() > 0);
    assert_eq!(std::fs::read_to_string(file)?, "version-gamma\n");
    let report = handle.context_report()?.expect("context report");
    assert_eq!(report.summarized_history_turns, 1);
    assert_eq!(report.unsummarized_history_turns(), 0);
    assert!(
        handle
            .snapshot()
            .messages
            .iter()
            .any(|m| matches!(m, DialogueMessage::Agent(text) if text.contains(FAILURE)))
    );
    Ok(())
}

fn goal_call(id: &str, args: serde_json::Value) -> ModelResponse {
    model_tool(id, "session_goal", args)
}

#[tokio::test]
async fn completion_gate_continues_partial_stop_in_the_same_command() {
    use serde_json::json;
    let dir = tempfile::tempdir().unwrap();
    let root = WorkspaceRoot::new(dir.path()).unwrap();
    let provider = Arc::new(Script(Mutex::new(VecDeque::from([
        goal_call(
            "start",
            json!({"action":"start", "outcome":"Implement A and B", "constraints":["Include B"]}),
        ),
        goal_call(
            "plan",
            json!({"action":"revise", "id":1, "revision":1, "outcome":"Implement A", "constraints":[]}),
        ),
        model_tool(
            "first-half",
            "write",
            json!({"path":"a.txt", "text":"ready"}),
        ),
        goal_call(
            "partial",
            json!({"action":"verify", "id":1, "revision":2, "passed":true, "coverage":["A works"], "evidence":"Only A works"}),
        ),
        reply(),
        model_tool(
            "second-half",
            "write",
            json!({"path":"b.txt", "text":"ready"}),
        ),
        model_tool("inspect-a", "read", json!({"path":"a.txt"})),
        model_tool("inspect-b", "read", json!({"path":"b.txt"})),
        goal_call(
            "verified",
            json!({"action":"verify", "id":1, "revision":2, "passed":true, "coverage":["A works", "B works"], "evidence":"Both artifacts observed"}),
        ),
        goal_call("finish", json!({"action":"complete", "id":1, "revision":2})),
        reply(),
    ]))));
    let session = open_with_provider(&root, provider.clone(), None);
    session
        .set_permission_mode(agentor_core::PermissionMode::Bypass)
        .unwrap();
    let original = "Implement A and B; include B.";
    assert!(matches!(
        session
            .send_message(original.into())
            .unwrap()
            .wait()
            .await
            .unwrap(),
        CommandResult::Completed { .. }
    ));
    assert!(provider.0.lock().unwrap().is_empty());
    let goal = session.goal().unwrap().unwrap();
    assert_eq!(goal.status, crate::goal::GoalStatus::Completed);
    let assignment = goal.assignment.unwrap();
    assert_eq!(assignment.user_request, original);
    assert_eq!(assignment.acceptance.constraints, ["Include B"]);
    assert_eq!(std::fs::read(dir.path().join("b.txt")).unwrap(), b"ready");
    assert_eq!(goal.verification.unwrap().coverage.len(), 2);
    assert_eq!(
        session
            .snapshot()
            .messages
            .iter()
            .filter(|message| matches!(message, DialogueMessage::User(_)))
            .count(),
        1
    );
}

#[tokio::test]
async fn completion_gate_rejects_stale_checks_after_workspace_and_artifact_changes() {
    use crate::journal::{ExternalActionKind, ExternalActionStatus};
    use serde_json::{Value, json};

    for operation in [
        "move",
        "mkdir",
        "file_restore",
        "artifact_write",
        "not_a_known_tool",
    ] {
        let dir = tempfile::tempdir().unwrap();
        let root = WorkspaceRoot::new(dir.path()).unwrap();
        let db = dir.path().join("sessions.db");
        let history = FileHistory::open(
            dir.path().join("history.db"),
            dir.path().join("versions.db"),
            agentor_storage::HistoryWorkspaceId::new("fixture").unwrap(),
        )
        .unwrap();
        let policy = tools::read_only_policy();
        let editing = Editing::default();
        let journal = Journal::open(db.clone(), "fixture", root.clone()).unwrap();
        struct MutationScript {
            operation: &'static str,
            journal: Mutex<Journal>,
            step: Mutex<usize>,
        }
        impl ModelProvider for MutationScript {
            fn stream(&self, req: ModelRequest, _: CancellationToken) -> ModelStream {
                let mut step = self.step.lock().unwrap();
                let tool_result = |id: &str| -> Value {
                    let text = req
                        .messages
                        .iter()
                        .rev()
                        .find_map(|msg| match msg {
                            Message::Tool(result) if result.tool_call_id == id => {
                                Some(result.content.as_str())
                            }
                            _ => None,
                        })
                        .unwrap();
                    serde_json::from_str(text).unwrap()
                };
                let complete =
                    |id| goal_call(id, json!({"action":"complete", "id":1, "revision":1}));
                let verify = |id, check| {
                    goal_call(
                        id,
                        json!({"action":"verify", "id":1,"revision":1,"passed":true,"coverage":["Observed original result"],"evidence":"fixture check succeeded","check_ids":[check]}),
                    )
                };
                let response = match *step {
                    0 => goal_call(
                        "start",
                        json!({"action":"start","outcome":"Keep result.txt ready"}),
                    ),
                    1 => model_tool("old", "write", json!({"path":"result.txt","text":"old"})),
                    2 => model_tool("read-old", "read", json!({"path":"result.txt"})),
                    3 => model_tool(
                        "ready",
                        "write",
                        json!({"path":"result.txt","text":"ready"}),
                    ),
                    4 => model_tool("snapshot", "read", json!({"path":"result.txt"})),
                    5 => model_tool("history", "file_history", json!({"path":"result.txt"})),
                    6 => {
                        let mut scope = self.journal.lock().unwrap().operation_scope();
                        scope.set_goal(agentor_core::GoalId(1), agentor_core::GoalRevision(1));
                        let check = scope
                            .begin(
                                ExternalActionKind::Exec,
                                agentor_protocol::CommandExecution::Foreground,
                                None,
                            )
                            .unwrap();
                        let id = check.id();
                        check
                            .finish(ExternalActionStatus::Exited {
                                success: true,
                                exit_code: Some(0),
                            })
                            .unwrap();
                        verify("verify", id)
                    }
                    7 => {
                        assert_eq!(
                            tool_result("verify")["goal"]["verification"]["passed"],
                            true
                        );
                        complete("candidate")
                    }
                    8 => {
                        assert!(tool_result("candidate").get("error").is_none());
                        let args = match self.operation {
                            "move" => {
                                json!({"path":"result.txt","destination":"renamed.txt"})
                            }
                            "mkdir" => json!({"path":"new-dir"}),
                            "file_restore" => {
                                let history = tool_result("history");
                                json!({"path":"result.txt","current":history["entries"].as_array().unwrap().iter().find(|entry| entry["before"].is_object()).unwrap()["after"]["version"],"target":history["entries"].as_array().unwrap().iter().find(|entry| entry["before"].is_object()).unwrap()["before"]["version"]})
                            }
                            "artifact_write" => json!({"id":"deliverable","text":"new"}),
                            _ => json!({}),
                        };
                        model_tool("mutation", self.operation, args)
                    }
                    9 => {
                        if self.operation != "not_a_known_tool" {
                            assert!(
                                tool_result("mutation").get("error").is_none(),
                                "{}: {}",
                                self.operation,
                                tool_result("mutation")
                            );
                        }
                        reply()
                    }
                    10 => {
                        assert!(
                            req.instructions
                                .as_deref()
                                .is_some_and(|text| text.contains("interim report"))
                        );
                        verify(
                            "stale",
                            tool_result("verify")["goal"]["verification"]["check_ids"][0]
                                .as_i64()
                                .unwrap(),
                        )
                    }
                    11 => {
                        assert!(
                            tool_result("stale")["error"]
                                .as_str()
                                .unwrap()
                                .contains("predates")
                        );
                        complete("stale-complete")
                    }
                    12 => {
                        assert!(tool_result("stale-complete").get("error").is_some());
                        goal_call(
                            "blocked",
                            json!({"action":"blocked","id":1,"revision":1,"evidence":"Fixture ended without a fresh check"}),
                        )
                    }
                    13 => reply(),
                    _ => panic!("unexpected model step"),
                };
                *step += 1;
                Box::pin(futures_util::stream::iter([Ok(ModelEvent::Completed(
                    response,
                ))]))
            }
        }
        let provider = Arc::new(MutationScript {
            operation,
            journal: Mutex::new(Journal::open(db.clone(), "fixture", root.clone()).unwrap()),
            step: Mutex::new(0),
        });
        let session = SessionHandle::from_parts(
            Session::new(
                "script".into(),
                String::new(),
                crate::test_support::definitions_for(policy, editing.format).unwrap(),
            ),
            provider.clone(),
            Workspace::new(&root).unwrap(),
            policy,
            editing,
            Some(journal),
            Some(history),
        )
        .unwrap();
        session
            .set_permission_mode(agentor_core::PermissionMode::Bypass)
            .unwrap();
        assert!(matches!(
            session
                .send_message("Keep result.txt ready".into())
                .unwrap()
                .wait()
                .await,
            Err(ref error) if error.is_assignment_paused()
        ));
        assert_eq!(*provider.step.lock().unwrap(), 14);
        let goal = session.goal().unwrap().unwrap();
        assert_eq!(goal.status, crate::goal::GoalStatus::Active);
        assert!(goal.verification.is_none());
        assert_eq!(
            Journal::saved_goal(&db, &SessionId::new("fixture").unwrap(), &root).unwrap(),
            Some(goal)
        );
        match operation {
            "move" => assert!(
                !dir.path().join("result.txt").exists() && dir.path().join("renamed.txt").is_file()
            ),
            "mkdir" => assert!(dir.path().join("new-dir").is_dir()),
            "file_restore" => assert_eq!(
                std::fs::read(dir.path().join("result.txt")).unwrap(),
                b"old"
            ),
            _ => (),
        }
    }
}

#[tokio::test]
async fn completion_gate_pauses_stalled_assignment_without_restart_on_discussion() {
    use serde_json::json;
    let dir = tempfile::tempdir().unwrap();
    let root = WorkspaceRoot::new(dir.path()).unwrap();
    let provider = Arc::new(Script(Mutex::new(VecDeque::from([
        goal_call("start", json!({"action":"start", "outcome":"Implement A"})),
        reply(),
        reply(),
        reply(),
        reply(),
        reply(), // A fresh discussion turn does not attach the goal.
    ]))));
    let session = open_with_provider(&root, provider.clone(), None);
    let error = session
        .send_message("Implement A".into())
        .unwrap()
        .wait()
        .await
        .unwrap_err();
    assert!(matches!(
        error,
        RuntimeError::Session(SessionError::IncompleteAssignment(_))
    ));
    assert!(session.can_continue_after(&error));
    assert_eq!(provider.0.lock().unwrap().len(), 1);
    session
        .send_message("Unrelated question".into())
        .unwrap()
        .wait()
        .await
        .unwrap();
    assert!(provider.0.lock().unwrap().is_empty());
    assert_eq!(
        session.goal().unwrap().unwrap().status,
        crate::goal::GoalStatus::Active
    );
}

#[tokio::test]
async fn completion_gate_preserves_question_attachment_and_saves_a_pause_after_answer() {
    use serde_json::json;
    for restored in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let root = WorkspaceRoot::new(dir.path()).unwrap();
        let db = dir.path().join("sessions.db");
        let provider = Arc::new(Script(Mutex::new(VecDeque::from([
            goal_call("start", json!({"action":"start","outcome":"Implement A"})),
            question(),
            reply(),
            reply(),
            reply(),
            reply(),
            question(),
            reply(),
        ]))));
        let session = open_with_provider(&root, provider.clone(), Some(&db));
        let CommandResult::WaitingForAnswer(q) = session
            .send_message("Implement A".into())
            .unwrap()
            .wait()
            .await
            .unwrap()
        else {
            panic!("expected assignment question")
        };
        let session = if restored {
            drop(session);
            open_with_provider(&root, provider.clone(), Some(&db))
        } else {
            session
        };
        let error = session
            .answer_question(AnswerQuestion {
                question_id: q.id,
                answer: QuestionAnswer::Text("A".into()),
            })
            .unwrap()
            .wait()
            .await
            .unwrap_err();
        assert!(matches!(
            error,
            RuntimeError::Session(SessionError::IncompleteAssignment(_))
        ));
        assert!(session.can_continue_after(&error));
        let CommandResult::WaitingForAnswer(q) = session
            .send_message("Unrelated question".into())
            .unwrap()
            .wait()
            .await
            .unwrap()
        else {
            panic!("expected side question")
        };
        let session = if restored {
            drop(session);
            open_with_provider(&root, provider.clone(), Some(&db))
        } else {
            session
        };
        assert!(matches!(
            session
                .answer_question(AnswerQuestion {
                    question_id: q.id,
                    answer: QuestionAnswer::Text("B".into())
                })
                .unwrap()
                .wait()
                .await
                .unwrap(),
            CommandResult::Completed { .. }
        ));
        assert_eq!(
            session.goal().unwrap().unwrap().status,
            crate::goal::GoalStatus::Active
        );
        assert!(provider.0.lock().unwrap().is_empty());
    }
}

#[tokio::test]
async fn completion_gate_does_not_commit_candidate_on_non_stop_finish() {
    use serde_json::json;
    for reason in [
        FinishReason::Length,
        FinishReason::ContentFilter,
        FinishReason::Other,
    ] {
        let dir = tempfile::tempdir().unwrap();
        let root = WorkspaceRoot::new(dir.path()).unwrap();
        let provider = Arc::new(Script(Mutex::new(VecDeque::from([
            goal_call("start", json!({"action":"start","outcome":"Implement A"})),
            goal_call(
                "verify",
                json!({"action":"verify","id":1,"revision":1,"passed":true,"coverage":["A"],"evidence":"observed A"}),
            ),
            goal_call("complete", json!({"action":"complete","id":1,"revision":1})),
            ModelResponse {
                finish_reason: reason,
                ..reply()
            },
        ]))));
        let session = open_with_provider(&root, provider.clone(), None);
        assert!(
            session
                .send_message("Implement A".into())
                .unwrap()
                .wait()
                .await
                .is_err()
        );
        let goal = session.goal().unwrap().unwrap();
        assert_eq!(goal.status, crate::goal::GoalStatus::Active);
        assert!(goal.verification.unwrap().passed);
        assert!(provider.0.lock().unwrap().is_empty());
    }
}

#[tokio::test]
async fn model_maintains_a_journalled_goal_across_compaction_and_reopen()
-> Result<(), Box<dyn std::error::Error>> {
    use serde_json::{Value, json};

    struct GoalScript {
        script: Script,
        root: WorkspaceRoot,
        database: PathBuf,
        observed: Mutex<Vec<(ModelRequest, Option<GoalSnapshot>)>>,
    }

    impl ModelProvider for GoalScript {
        fn stream(&self, request: ModelRequest, cancellation: CancellationToken) -> ModelStream {
            let id = SessionId::new("fixture").unwrap();
            let saved = Journal::saved_goal(&self.database, &id, &self.root).unwrap();
            self.observed.lock().unwrap().push((request.clone(), saved));
            self.script.stream(request, cancellation)
        }
    }

    let calls = |entries: Vec<(&str, Value)>| ModelResponse {
        message: AssistantMessage {
            content: None,
            tool_calls: entries
                .into_iter()
                .map(|(id, args)| ToolCall {
                    id: id.into(),
                    name: crate::goal::tool::NAME.into(),
                    arguments: serde_json::from_value(args).unwrap(),
                })
                .collect(),
        },
        finish_reason: FinishReason::ToolCalls,
        usage: None,
    };
    let dir = tempfile::tempdir()?;
    let root = WorkspaceRoot::new(dir.path())?;
    let database = dir.path().join("sessions.db");
    use crate::journal::{ExternalActionKind, ExternalActionStatus};
    let journal = Journal::open(database.clone(), "fixture", root.clone())?;
    let record = |revision, exit: Option<i64>| -> Result<i64, Box<dyn std::error::Error>> {
        let mut scope = journal.operation_scope();
        scope.set_goal(
            agentor_core::GoalId(1),
            agentor_core::GoalRevision(revision),
        );
        let attempt = scope.begin(
            ExternalActionKind::Exec,
            agentor_protocol::CommandExecution::Foreground,
            None,
        )?;
        let id = attempt.id();
        if let Some(code) = exit {
            attempt.finish(ExternalActionStatus::Exited {
                exit_code: Some(code),
                success: code == 0,
            })?;
        } else {
            attempt.finish(ExternalActionStatus::Cancelled)?;
        }
        Ok(id)
    };
    let stale_check = record(1, Some(0))?;
    let failed_check = record(2, Some(1))?;
    let interrupted_check = record(2, None)?;
    let earlier_success = record(2, Some(0))?;
    let passed_check = record(2, Some(0))?;
    drop(journal);
    let provider = Arc::new(GoalScript {
        root: root.clone(),
        database: database.clone(),
        observed: Mutex::default(),
        script: Script(Mutex::new(VecDeque::from([
            calls(vec![(
                "start",
                json!({"action":"start", "outcome":"Preserve work"}),
            )]),
            calls(vec![
                (
                    "revise",
                    json!({"action":"revise", "id":1, "revision":1,
                    "outcome":"Recover dialogue", "constraints":["Do not replay commands"]}),
                ),
                ("stale", json!({"action":"cancel", "id":1, "revision":1})),
            ]),
            calls(vec![(
                "blocked",
                json!({"action":"blocked", "id":1, "revision":2, "evidence":"The fixture pauses before compaction"}),
            )]),
            reply(),
            reply(), // Tool-free compaction request.
            calls(vec![
                (
                    "failed",
                    json!({"action":"verify", "id":1, "revision":2, "passed":false, "evidence":"Recovery repeated an action", "check_ids":[failed_check]}),
                ),
                (
                    "premature",
                    json!({"action":"complete", "id":1, "revision":2}),
                ),
            ]),
            calls(vec![
                (
                    "forged",
                    json!({"action":"verify", "id":1, "revision":2, "passed":true, "evidence":"claim", "coverage":["Observed recovery"], "check_ids":[failed_check]}),
                ),
                (
                    "old-check",
                    json!({"action":"verify", "id":1, "revision":2, "passed":true, "evidence":"claim", "coverage":["Observed recovery"], "check_ids":[stale_check]}),
                ),
                (
                    "unknown-check",
                    json!({"action":"verify", "id":1, "revision":2, "passed":true, "evidence":"claim", "coverage":["Observed recovery"], "check_ids":[interrupted_check]}),
                ),
                (
                    "earlier-check",
                    json!({"action":"verify", "id":1, "revision":2, "passed":true, "evidence":"claim", "coverage":["Observed recovery"], "check_ids":[earlier_success]}),
                ),
                (
                    "verified",
                    json!({"action":"verify", "id":1, "revision":2, "passed":true, "evidence":"Recovery after repair did not repeat the action", "coverage":["Observed recovery"], "check_ids":[passed_check]}),
                ),
                (
                    "complete",
                    json!({"action":"complete", "id":1, "revision":2}),
                ),
            ]),
            reply(),
        ]))),
    });
    let session = open_with_provider(&root, provider.clone(), Some(&database));
    let mut updates = session.subscribe_goal();
    assert!(updates.borrow_and_update().is_none());
    assert!(
        session
            .send_message("Preserve work".into())?
            .wait()
            .await
            .is_err()
    );
    let revised = updates.borrow_and_update().clone().unwrap();
    assert_eq!(revised.revision.0, 2);
    assert_eq!(revised.spec.outcome, "Recover dialogue");
    assert_eq!(revised.spec.constraints, ["Do not replay commands"]);
    let mut events = session.subscribe();
    session.generate_compaction(NonZeroUsize::MIN).await?;
    let changed = events.try_recv()?;
    assert_eq!(changed.kind, SessionEventKind::CompactionChanged);
    assert_eq!(changed.command_id, None);
    assert!(!updates.has_changed()?);
    drop(session);

    let session = open_with_provider(&root, provider.clone(), Some(&database));
    assert_eq!(session.subscribe_goal().borrow().as_ref(), Some(&revised));
    session
        .send_message("Verify recovery".into())?
        .wait()
        .await?;
    let completed = session.goal()?.unwrap();
    assert_eq!(completed.status, crate::goal::GoalStatus::Completed);
    assert_eq!(completed.revision.0, 3);

    let seen = provider.observed.lock().unwrap();
    assert!(
        seen[0]
            .0
            .tools
            .iter()
            .any(|tool| tool.name == crate::goal::tool::NAME)
    );
    assert_eq!(seen[1].1.as_ref().unwrap().revision.0, 1);
    assert_eq!(seen[2].1.as_ref(), Some(&revised));
    assert!(seen[2].0.messages.iter().any(|message| matches!(message,
        Message::Tool(result) if result.tool_call_id == "stale" && result.content.contains("expected goal revision")
    )));
    assert!(seen[4].0.tools.is_empty());
    assert!(seen[5].0.messages.iter().any(|message| matches!(message,
        Message::System { content } if content.starts_with("Current user goal:") && content.contains("Do not replay commands")
    )));
    let failed = seen[6].1.as_ref().unwrap();
    assert_eq!(failed.status, crate::goal::GoalStatus::Active);
    assert!(!failed.verification.as_ref().unwrap().passed);
    assert!(seen[6].0.messages.iter().any(|message| matches!(message,
        Message::Tool(result) if result.tool_call_id == "premature" && result.content.contains("requires passing verification")
    )));
    for (id, reason) in [
        ("forged", "disagrees with the recorded check exits"),
        ("old-check", "not a process in the current goal revision"),
        ("unknown-check", "has no recorded exit"),
    ] {
        assert!(seen[7].0.messages.iter().any(|message| matches!(message,
            Message::Tool(result) if result.tool_call_id == id && result.content.contains(reason)
        )), "missing rejection for {id}");
    }
    assert!(seen[7].0.messages.iter().any(|message| matches!(message,
        Message::Tool(result) if result.tool_call_id == "earlier-check" && !result.content.contains("error")
    )));
    assert!(completed.verification.as_ref().unwrap().passed);
    let verified = seen[7].1.as_ref().unwrap();
    assert_eq!(verified.status, crate::goal::GoalStatus::Active);
    assert_eq!(verified.verification, completed.verification);
    assert_eq!(
        completed.assignment.as_ref().unwrap().user_request,
        "Preserve work"
    );
    Ok(())
}

#[cfg(any(windows, unix))]
#[tokio::test]
async fn reopened_goal_accepts_successful_retry_after_a_failed_ordinary_check()
-> Result<(), Box<dyn std::error::Error>> {
    use crate::journal::{ExternalActionKind, ExternalActionStatus};
    use serde_json::json;

    let dir = tempfile::tempdir()?;
    let root = WorkspaceRoot::new(dir.path())?;
    let db = dir.path().join("sessions.db");
    let provider = Arc::new(Script(Mutex::default()));
    let session = open_with_provider(&root, provider.clone(), Some(&db));
    session.set_permission_mode(agentor_core::PermissionMode::Bypass)?;
    let goal = session.set_goal("Keep result.txt equal to ready")?;
    let check = || {
        let (shell, script) = if cfg!(windows) {
            (
                PathBuf::from(std::env::var_os("SystemRoot").unwrap())
                    .join("System32/WindowsPowerShell/v1.0/powershell.exe"),
                "if ([IO.File]::ReadAllText((Join-Path (Get-Location) 'result.txt')) -ceq 'ready') { exit 0 } else { exit 1 }",
            )
        } else {
            (
                PathBuf::from("/bin/sh"),
                "test \"$(cat result.txt)\" = ready",
            )
        };
        session
            .prepare_local_command(crate::process::LocalCommand::shell(shell, script.into())?)
            .map_err(|error| -> Box<dyn std::error::Error> { error.into() })
    };
    let path = dir.path().join("result.txt");
    std::fs::write(&path, b"wrong")?;
    assert_eq!(
        check()?
            .run(CancellationToken::new())
            .await?
            .status
            .unwrap()
            .code(),
        Some(1)
    );
    std::fs::write(&path, b"ready")?;
    assert_eq!(
        check()?
            .run(CancellationToken::new())
            .await?
            .status
            .unwrap()
            .code(),
        Some(0)
    );
    let actions = Journal::external_actions(&db, &SessionId::new("fixture")?, &root)?;
    let passed = actions.last().unwrap();
    assert_eq!(passed.kind, ExternalActionKind::Shell);
    assert_eq!(passed.goal, Some((goal.id, goal.revision)));
    assert_eq!(
        passed.status,
        ExternalActionStatus::Exited {
            exit_code: Some(0),
            success: true
        }
    );
    drop(session);
    let call = |id: &str, arguments| ToolCall {
        id: id.into(),
        name: crate::goal::tool::NAME.into(),
        arguments,
    };
    provider.0.lock().unwrap().extend([ModelResponse {
        message: AssistantMessage {
            content: None, tool_calls: vec![
            call("checks", serde_json::from_value(json!({"action":"checks"}))?),
            call("verify", serde_json::from_value(json!({"action":"verify", "id":goal.id, "revision":goal.revision, "passed":true, "evidence":"result.txt contains ready", "check_ids":[passed.id]}))?),
            call("finish", serde_json::from_value(json!({"action":"complete", "id":goal.id, "revision":goal.revision}))?),
        ] },
        finish_reason: FinishReason::ToolCalls, usage: None,
    }, reply()]);
    let session = open_with_provider(&root, provider, Some(&db));
    session
        .send_message("Assess the saved check".into())?
        .wait()
        .await?;
    let saved = session.goal()?.unwrap();
    assert_eq!(saved.status, crate::goal::GoalStatus::Completed);
    assert!(saved.verification.as_ref().unwrap().passed);
    assert_eq!(std::fs::read(path)?, b"ready");
    Ok(())
}

#[tokio::test]
async fn journal_records_a_queued_turn_and_its_continuation_without_replaying_them()
-> Result<(), Box<dyn std::error::Error>> {
    use crate::saved_sessions::{ExternalActionKind, ExternalActionStatus, SavedSessions};
    use agentor_protocol::AnswerQuestion;

    let dir = tempfile::tempdir()?;
    let root = WorkspaceRoot::new(dir.path())?;
    let database = dir.path().join("sessions.db");
    let session = open(&root, &database, VecDeque::from([question(), reply()]));
    let CommandResult::WaitingForAnswer(question) =
        session.send_message("private turn".into())?.wait().await?
    else {
        panic!("expected a question");
    };
    session
        .answer_question(AnswerQuestion {
            question_id: question.id,
            answer: QuestionAnswer::Skipped,
        })?
        .wait()
        .await?;
    let saved = SavedSessions::new(dir.path(), database)?;
    let records = saved.external_actions(&SessionId::new("fixture")?)?;
    assert_eq!(
        records
            .iter()
            .map(|action| (action.kind, action.status))
            .collect::<Vec<_>>(),
        [
            (ExternalActionKind::Turn, ExternalActionStatus::NeedsInput),
            (
                ExternalActionKind::ContinueTurn,
                ExternalActionStatus::Completed
            ),
        ]
    );
    assert_ne!(records[0].command_id, records[1].command_id);
    assert!(!serde_json::to_string(&records)?.contains("private turn"));
    Ok(())
}

fn open(
    root: &WorkspaceRoot,
    database: &std::path::Path,
    responses: VecDeque<ModelResponse>,
) -> SessionHandle {
    open_with_provider(
        root,
        Arc::new(Script(Mutex::new(responses))),
        Some(database),
    )
}

fn open_with_provider(
    root: &WorkspaceRoot,
    provider: Arc<dyn ModelProvider>,
    database: Option<&std::path::Path>,
) -> SessionHandle {
    let policy = tools::read_only_policy();
    let editing = Editing::default();
    SessionHandle::from_parts(
        Session::new(
            "script".into(),
            String::new(),
            crate::test_support::definitions_for(policy, editing.format).unwrap(),
        ),
        provider,
        Workspace::new(root).unwrap(),
        policy,
        editing,
        database.map(|database| {
            Journal::open(database.to_path_buf(), "fixture", root.clone()).unwrap()
        }),
        None,
    )
    .unwrap()
}

#[test]
fn rejects_empty_goals_without_changing_the_session() -> Result<(), Box<dyn std::error::Error>> {
    let dir = tempfile::tempdir()?;
    let root = WorkspaceRoot::new(dir.path())?;
    let session = open_with_provider(&root, Arc::new(Script(Mutex::new(VecDeque::new()))), None);
    assert!(session.set_goal("  ").is_err());
    assert!(session.goal()?.is_none());
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn changes_model_at_the_next_request_of_an_active_turn()
-> Result<(), Box<dyn std::error::Error>> {
    use futures_util::StreamExt;
    use serde_json::json;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct First(Arc<tokio::sync::Notify>);
    impl ModelProvider for First {
        fn stream(&self, request: ModelRequest, _: CancellationToken) -> ModelStream {
            self.0.notify_one();
            assert_eq!(request.model, "script");
            futures_util::stream::iter([Ok(ModelEvent::Completed(model_tool(
                "read-1",
                "read",
                json!({"path": "fixture.txt"}),
            )))])
            .boxed()
        }
    }
    struct Second(AtomicUsize);
    impl ModelProvider for Second {
        fn stream(&self, request: ModelRequest, _: CancellationToken) -> ModelStream {
            self.0.fetch_add(1, Ordering::SeqCst);
            assert_eq!(request.model, "large");
            assert!(request.messages.iter().any(|message| matches!(message, Message::Tool(result) if result.tool_call_id == "read-1")));
            futures_util::stream::iter([Ok(ModelEvent::Completed(reply()))]).boxed()
        }
    }

    let dir = tempfile::tempdir()?;
    std::fs::write(dir.path().join("fixture.txt"), "contents")?;
    let root = WorkspaceRoot::new(dir.path())?;
    let database = dir.path().join("sessions.sqlite");
    let started = Arc::new(tokio::sync::Notify::new());
    let session = open_with_provider(&root, Arc::new(First(started.clone())), Some(&database));
    session.set_goal("Switch without stopping")?;
    let turn = tokio::spawn({
        let session = session.clone();
        async move { session.send_message("Read the file".into())?.wait().await }
    });
    started.notified().await;
    let policy = tools::read_only_policy();
    let editing = Editing::default();
    let replacement = SessionHandle::from_parts(
        Session::new(
            "large".into(),
            String::new(),
            crate::test_support::definitions_for(policy, editing.format)?,
        ),
        Arc::new(Second(AtomicUsize::new(0))),
        Workspace::new(&root)?,
        policy,
        editing,
        Some(Journal::open(database.clone(), "fixture", root.clone())?),
        None,
    )?;
    session.queue_model(replacement.prepared_model()?)?;
    let outcome = turn.await?;
    assert!(outcome.is_ok(), "active turn failed: {outcome:?}");
    outcome?;
    let journal = Journal::open(database, "fixture", root)?;
    let mut restored = Session::new("large".into(), String::new(), Vec::new());
    journal.restore(&mut restored)?;
    assert_eq!(restored.model(), "large");
    assert_eq!(
        restored.goal().map(|goal| goal.snapshot().spec.outcome),
        Some("Switch without stopping".into())
    );
    assert!(restored.history()?.iter().any(|message| matches!(message, Message::Assistant(assistant) if assistant.content.as_deref() == Some("Done"))));
    Ok(())
}

struct Stalled(Mutex<Option<tokio::sync::oneshot::Sender<()>>>);

async fn task_event(
    events: &mut broadcast::Receiver<SessionEvent>,
) -> (SessionEvent, TaskProjection) {
    let event = tokio::time::timeout(Duration::from_secs(5), events.recv())
        .await
        .unwrap()
        .unwrap();
    let SessionEventKind::TaskUpdated(task) = event.kind else {
        panic!("expected task update: {event:?}")
    };
    assert_eq!(event.command_id, None);
    (event, task)
}

#[tokio::test]
async fn task_updates_follow_the_bound_mailbox_not_the_session_name() {
    use agentor_agents::{AgentInstanceId, AgentProfileId, Member, Team, TeamId};
    let directory = tempfile::tempdir().unwrap();
    let config = directory.path().join("config.toml");
    std::fs::write(&config, "[defaults]\nmodel = 'fixture/default'\n[providers.fixture]\ntype = 'openai-compatible'\nbase_url = 'http://127.0.0.1/v1'\napi_key = 'fixture'\n[providers.fixture.models.default]\nid = 'test'\n").unwrap();
    let runtime = Arc::new(Runtime::default());
    let team = Arc::new(Team::new(
        TeamId("test".into()),
        "inspect".into(),
        Member {
            instance_id: AgentInstanceId("actual-agent".into()),
            profile_id: AgentProfileId("default".into()),
            identity_id: None,
        },
    ));
    let mailbox = crate::agents::BackgroundAgents::new(Arc::new(runtime.team_host.clone()), team)
        .coordinator();
    let options = SessionOptions {
        bootstrap: BootstrapOptions {
            directory: directory.path(),
            home: None,
            config_path: Some(&config),
            profile: None,
            policy: tools::read_only_policy(),
            environment: None,
        },
        id: SessionId::new("unrelated-session").unwrap(),
        journal_path: None,
        history: None,
        environment: None,
    };
    let session = runtime
        .open_session_with_mailbox(options, mailbox, || Ok(()))
        .unwrap();
    assert_eq!(session.snapshot().agent_id.as_deref(), Some("actual-agent"));
    let mut events = session.subscribe();
    let (key, _) = session.start_workflow_check("missing.toml".into()).unwrap();
    for status in [TaskState::Queued, TaskState::Running, TaskState::Failed] {
        let (event, task) = task_event(&mut events).await;
        assert_eq!(event.agent_id.as_deref(), Some("actual-agent"));
        assert_eq!(event.session_id.as_deref(), Some("unrelated-session"));
        assert_eq!(
            task,
            TaskProjection {
                id: key.identity(),
                status
            }
        );
    }
    assert_eq!(session.snapshot().tasks[0].status, TaskState::Failed);
}

#[tokio::test]
async fn cancellation_and_late_observations_do_not_regress_task_projections() {
    let directory = tempfile::tempdir().unwrap();
    let root = WorkspaceRoot::new(directory.path()).unwrap();
    let (ready, start) = tokio::sync::oneshot::channel();
    let session = open_with_provider(&root, Arc::new(Stalled(Mutex::new(Some(ready)))), None);
    let mut events = session.subscribe();
    let (key, handle) = session.start_background_prompt("stall").unwrap();
    assert_eq!(session.snapshot().tasks[0].status, TaskState::Queued);
    start.await.unwrap();
    assert_eq!(session.cancel_task(key).unwrap(), CancelOutcome::Requested);
    for (revision, status) in [
        TaskState::Queued,
        TaskState::Running,
        TaskState::Cancelling,
        TaskState::Cancelled,
    ]
    .into_iter()
    .enumerate()
    {
        let (event, task) = task_event(&mut events).await;
        assert_eq!(event.revision, revision as u64 + 1);
        assert_eq!(event.agent_id, None);
        assert_eq!(
            task,
            TaskProjection {
                id: key.identity(),
                status
            }
        );
    }
    assert_eq!(
        handle.wait().await.status(),
        agentor_tasks::TaskStatus::Cancelled
    );
    let terminal = session.snapshot();
    session
        .inner
        .view
        .observe_task(key, agentor_tasks::TaskStatus::Running, true);
    assert_eq!(session.snapshot(), terminal);
    let (queued, _) = session.start_background_prompt("never started").unwrap();
    session.cancel_task(queued).unwrap();
    for status in [TaskState::Queued, TaskState::Cancelled] {
        assert_eq!(
            task_event(&mut events).await.1,
            TaskProjection {
                id: queued.identity(),
                status
            }
        );
    }
    assert_eq!(session.snapshot().tasks.len(), 2);
}

#[tokio::test]
async fn task_queries_filter_by_family_and_preserve_submission_order() {
    let directory = tempfile::tempdir().unwrap();
    let root = WorkspaceRoot::new(directory.path()).unwrap();
    let session = open_with_provider(&root, Arc::new(Script(Mutex::default())), None);
    let (first, _) = session.start_workflow_check("first.toml".into()).unwrap();
    let (prompt, _) = session.start_background_prompt("text").unwrap();
    let (last, _) = session.start_workflow_check("last.toml".into()).unwrap();
    for key in [first, prompt, last] {
        session.cancel_task(key).unwrap();
    }
    let tasks = session.snapshot().tasks;
    assert_eq!(
        session.query(SessionQuery::Tasks(None)),
        QueryResult::Tasks(tasks.clone())
    );
    assert_eq!(
        session.query(SessionQuery::Tasks(Some(TaskType::WorkflowCheck))),
        QueryResult::Tasks(vec![tasks[0], tasks[2]])
    );
    assert_eq!(
        session.query(SessionQuery::Tasks(Some(TaskType::Compaction))),
        QueryResult::Tasks(vec![])
    );
    let summaries = session.tasks_by_type(TaskType::Prompt).unwrap();
    assert_eq!(summaries.len(), 1);
    assert_eq!(summaries[0].key, prompt);
}

#[tokio::test]
async fn lagged_subscription_recovers_distinct_task_families_and_terminal_states() {
    let directory = tempfile::tempdir().unwrap();
    let root = WorkspaceRoot::new(directory.path()).unwrap();
    let session = open_with_provider(
        &root,
        Arc::new(Script(Mutex::new([reply(), reply(), reply()].into()))),
        None,
    );
    session
        .send_message("one".into())
        .unwrap()
        .wait()
        .await
        .unwrap();
    let mut lagged = session.updates();
    lagged.recv().await.unwrap();
    let mut events = session.subscribe();
    let (prompt, _) = session.start_background_prompt("text").unwrap();
    let (compaction, _) = session.start_compaction(NonZeroUsize::MIN).unwrap();
    assert_eq!(prompt.local_number(), compaction.local_number());
    assert_ne!(prompt.identity(), compaction.identity());
    for _ in 0..6 {
        task_event(&mut events).await;
    }
    for _ in 0..65 {
        let (key, _) = session.start_workflow_check("unused.toml".into()).unwrap();
        session.cancel_task(key).unwrap();
    }
    let Some(SessionUpdate::Snapshot(snapshot)) = lagged.recv().await else {
        panic!("expected recovery snapshot")
    };
    let tasks: Vec<_> = snapshot
        .tasks
        .iter()
        .filter(|task| task.id.task_type != TaskType::Turn)
        .copied()
        .collect();
    assert_eq!(tasks.len(), 67);
    for (key, task) in [prompt, compaction].into_iter().zip(&tasks) {
        assert_eq!(
            *task,
            TaskProjection {
                id: key.identity(),
                status: TaskState::Completed
            }
        );
    }
    assert!(
        tasks[2..]
            .iter()
            .all(|task| task.status == TaskState::Cancelled)
    );
    assert_eq!(snapshot, session.snapshot());
}

#[tokio::test]
async fn queued_and_scoped_turns_report_the_same_truncated_completion() {
    let dir = tempfile::tempdir().unwrap();
    let root = WorkspaceRoot::new(dir.path()).unwrap();
    let truncated = || ModelResponse {
        finish_reason: FinishReason::Length,
        ..reply()
    };
    let session = open_with_provider(
        &root,
        Arc::new(Script(Mutex::new([truncated(), truncated()].into()))),
        None,
    );
    let command = SessionCommand::Send("long answer".into());
    let queued = session
        .submit(command.clone())
        .unwrap()
        .wait()
        .await
        .unwrap();
    assert_eq!(
        queued,
        CommandResult::Completed {
            text: Some("Done".into()),
            finish_reason: agentor_protocol::FinishReason::Length
        }
    );
    let mut streamed = String::new();
    let scoped = session
        .execute_turn(command, &CancellationToken::new(), |event| {
            if let Progress::TextDelta(text) = event {
                streamed.push_str(text);
            }
            Ok(())
        })
        .await
        .unwrap();
    assert_eq!(streamed, "Done");
    assert_eq!(queued, scoped);
}

#[tokio::test]
async fn queued_commands_survive_disconnect_and_keep_fifo_order() {
    let directory = tempfile::tempdir().unwrap();
    let root = WorkspaceRoot::new(directory.path()).unwrap();
    let id = SessionId::new("fixture").unwrap();
    let open = || {
        open_with_provider(
            &root,
            Arc::new(Script(Mutex::new([reply(), reply()].into()))),
            None,
        )
    };
    let prepared = open();
    let runtime = prepared.runtime();
    let session = runtime
        .register_configured(root.as_path().to_owned(), id.clone(), prepared, None)
        .unwrap();
    assert!(matches!(
        runtime.register_configured(root.as_path().to_owned(), id.clone(), open(), None),
        Err(RuntimeError::AlreadyOpen)
    ));
    let listener = session.updates();
    let first = session.submit(SessionCommand::Send("one".into())).unwrap();
    let second = session.submit(SessionCommand::Send("two".into())).unwrap();
    assert_eq!(
        session.snapshot().queued_commands,
        [first.id(), second.id()]
    );
    assert!(matches!(
        runtime.close_session(&session),
        Err(RuntimeError::Busy)
    ));
    drop((listener, first, second, session));
    let session = runtime.session(root.as_path(), &id).unwrap();
    let shared = session.runtime();
    drop(runtime);
    let mut updates = session.updates();
    assert_eq!(
        updates.recv().await,
        Some(SessionUpdate::Snapshot(session.snapshot()))
    );
    let mut completed = 0;
    while completed < 2 {
        let Some(SessionUpdate::Event(event)) =
            tokio::time::timeout(Duration::from_secs(5), updates.recv())
                .await
                .unwrap()
        else {
            panic!("expected a live event")
        };
        assert_eq!(event.session_id.as_deref(), Some("fixture"));
        assert_eq!(event.instance_id, session.snapshot().instance_id);
        assert!(event.command_id.is_some());
        if event.kind == SessionEventKind::Completed {
            completed += 1;
        }
    }
    assert_eq!(
        session.snapshot().messages.as_slice(),
        [
            DialogueMessage::User("one".into()),
            DialogueMessage::Agent("Done".into()),
            DialogueMessage::User("two".into()),
            DialogueMessage::Agent("Done".into())
        ]
    );
    assert!(session.snapshot().queued_commands.is_empty());
    assert_eq!(session.snapshot().active_command, None);
    shared.close_session(&session).unwrap();
    assert!(session.runtime().session(root.as_path(), &id).is_none());
}

#[tokio::test]
async fn cancelled_waiter_finishes_before_a_stalled_head_and_lag_recovers() {
    let directory = tempfile::tempdir().unwrap();
    let root = WorkspaceRoot::new(directory.path()).unwrap();
    let (ready, start) = tokio::sync::oneshot::channel();
    let session = open_with_provider(&root, Arc::new(Stalled(Mutex::new(Some(ready)))), None);
    let head = session.submit(SessionCommand::Send("wait".into())).unwrap();
    start.await.unwrap();
    let mut updates = session.updates();
    assert_eq!(
        updates.recv().await,
        Some(SessionUpdate::Snapshot(session.snapshot()))
    );
    for _ in 0..70 {
        let pending = session
            .submit(SessionCommand::Send("never".into()))
            .unwrap();
        let key = pending.task_key();
        assert_eq!(session.cancel_task(key).unwrap(), CancelOutcome::Requested);
        assert_eq!(
            session.cancel_task(key).unwrap(),
            CancelOutcome::AlreadyFinishedOrCancelling
        );
        assert_eq!(
            session
                .wait_tasks(&[key], crate::task_control::WaitFor::All)
                .await
                .unwrap(),
            Some(vec![(key, crate::tasks::TaskStatus::Cancelled)])
        );
        assert!(matches!(
            tokio::time::timeout(Duration::from_secs(5), pending.wait())
                .await
                .unwrap(),
            Err(RuntimeError::Cancelled)
        ));
    }
    assert_eq!(session.snapshot().active_command, Some(head.id()));
    assert!(session.snapshot().queued_commands.is_empty());
    assert_eq!(
        updates.recv().await,
        Some(SessionUpdate::Snapshot(session.snapshot()))
    );
    assert!(session.cancel_command(head.id()));
    assert!(matches!(head.wait().await, Err(RuntimeError::Cancelled)));
    let event = loop {
        match updates.recv().await {
            Some(SessionUpdate::Event(event)) if event.kind == SessionEventKind::Cancelled => {
                break event;
            }
            Some(_) => continue,
            None => panic!("expected cancellation after recovery"),
        }
    };
    assert!(event.revision <= session.snapshot().revision);
    assert_eq!(
        session.query(SessionQuery::Phase),
        QueryResult::Phase(SessionPhase::Idle)
    );
}

#[tokio::test]
async fn queued_commands_validate_against_the_latest_question() {
    use crate::saved_sessions::{ExternalActionKind, ExternalActionStatus, SavedSessions};

    let directory = tempfile::tempdir().unwrap();
    let root = WorkspaceRoot::new(directory.path()).unwrap();
    let database = root.as_path().join("sessions.db");
    let session = open_with_provider(
        &root,
        Arc::new(Script(Mutex::new([question(), reply()].into()))),
        Some(&database),
    );
    let first = session.send_message("one".into()).unwrap();
    let rejected = session.submit(SessionCommand::Send("two".into())).unwrap();
    let answered = session
        .submit(SessionCommand::Answer(AnswerQuestion {
            question_id: QuestionId(1),
            answer: QuestionAnswer::Text("yes".into()),
        }))
        .unwrap();
    let saved = SavedSessions::new(root.as_path(), database).unwrap();
    let id = SessionId::new("fixture").unwrap();
    let queued = || {
        saved
            .external_actions(&id)
            .unwrap()
            .into_iter()
            .filter(|action| action.kind == ExternalActionKind::QueuedTurn)
            .map(|action| action.status)
            .collect::<Vec<_>>()
    };
    assert_eq!(queued(), [ExternalActionStatus::OutcomeUnknown; 2]);
    assert!(matches!(
        first.wait().await,
        Ok(CommandResult::WaitingForAnswer(_))
    ));
    assert!(matches!(
        rejected.wait().await,
        Err(RuntimeError::WaitingForAnswer)
    ));
    assert_eq!(
        answered.wait().await.unwrap(),
        CommandResult::Completed {
            text: Some("Done".into()),
            finish_reason: agentor_protocol::FinishReason::Stop
        }
    );
    assert!(session.snapshot().queued_commands.is_empty());
    assert_eq!(
        queued(),
        [
            ExternalActionStatus::Failed,
            ExternalActionStatus::Completed
        ]
    );
    let records = saved.external_actions(&id).unwrap();
    let continued = records
        .iter()
        .find(|action| action.kind == ExternalActionKind::ContinueTurn)
        .unwrap();
    let admission = records
        .iter()
        .find(|action| Some(action.id) == continued.parent_id)
        .unwrap();
    assert_eq!(admission.kind, ExternalActionKind::QueuedTurn);
    assert_eq!(admission.command_id, continued.command_id);
}

#[test]
fn pending_permission_holds_the_policy_until_the_command_is_dropped() {
    let directory = tempfile::tempdir().unwrap();
    let root = WorkspaceRoot::new(directory.path()).unwrap();
    let session = open_with_provider(&root, Arc::new(Script(Mutex::new(VecDeque::new()))), None);
    session
        .set_permission_mode(PermissionMode::ReadWrite)
        .unwrap();
    let command = session
        .prepare_local_command(crate::process::LocalCommand::direct(
            "unused".into(),
            Vec::new(),
        ))
        .unwrap();
    assert!(command.request_id().is_some());
    assert!(matches!(
        session.set_permission_mode(PermissionMode::ReadOnly),
        Err(RuntimeError::Busy)
    ));
    drop(command);
    assert!(session.permissions().subscribe().snapshot().is_empty());
    session
        .set_permission_mode(PermissionMode::ReadOnly)
        .unwrap();
}

impl ModelProvider for Stalled {
    fn stream(&self, _: ModelRequest, _: CancellationToken) -> ModelStream {
        self.0.lock().unwrap().take().unwrap().send(()).unwrap();
        Box::pin(futures_util::stream::pending())
    }
}

#[tokio::test]
async fn desktop_recovery_resumes_suspended_model_but_not_explicit_stop() {
    for suspend in [true, false] {
        let directory = tempfile::tempdir().unwrap();
        let root = WorkspaceRoot::new(directory.path()).unwrap();
        let database = directory.path().join("sessions.db");
        let (ready, start) = tokio::sync::oneshot::channel();
        let first = open_with_provider(
            &root,
            Arc::new(Stalled(Mutex::new(Some(ready)))),
            Some(&database),
        );
        let turn = first
            .submit_mode(
                SessionCommand::Send("Continue this".into()),
                None,
                true,
                |_| Ok(()),
            )
            .unwrap();
        tokio::time::timeout(Duration::from_secs(5), start)
            .await
            .unwrap()
            .unwrap();
        if suspend {
            turn.suspend_for_reopen();
        } else {
            turn.cancel();
        }
        assert!(matches!(turn.wait().await, Err(RuntimeError::Cancelled)));
        drop(first);

        let reopened = open_with_provider(
            &root,
            Arc::new(Script(Mutex::new([reply()].into()))),
            Some(&database),
        );
        let resumed = reopened
            .try_resume_interrupted_with_progress(|_| Ok(()))
            .unwrap();
        if suspend {
            assert!(matches!(
                resumed.unwrap().wait().await.unwrap(),
                CommandResult::Completed { .. }
            ));
            assert_eq!(
                reopened.snapshot().messages.len(),
                2,
                "do not duplicate the prompt"
            );
        } else {
            assert!(resumed.is_none());
        }
    }
}

#[tokio::test]
async fn a_running_session_can_be_cancelled_without_blocking_another_session() {
    let directory = tempfile::tempdir().unwrap();
    let root = WorkspaceRoot::new(directory.path()).unwrap();
    let (ready, start) = tokio::sync::oneshot::channel();
    let first = open_with_provider(&root, Arc::new(Stalled(Mutex::new(Some(ready)))), None);
    let second = open_with_provider(&root, Arc::new(Script(Mutex::new([reply()].into()))), None);
    let first_turn = first.send_message("Wait".into()).unwrap();
    tokio::time::timeout(Duration::from_secs(5), start)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(first.snapshot().phase, SessionPhase::Running);
    assert!(matches!(
        first.send_message("Again".into()),
        Err(RuntimeError::Busy)
    ));
    let second_turn = second.send_message("Reply".into()).unwrap();
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(5), second_turn.wait())
            .await
            .unwrap()
            .unwrap(),
        CommandResult::Completed {
            text: Some("Done".into()),
            finish_reason: agentor_protocol::FinishReason::Stop
        }
    );
    first_turn.cancel();
    assert!(matches!(
        tokio::time::timeout(Duration::from_secs(5), first_turn.wait())
            .await
            .unwrap(),
        Err(RuntimeError::Cancelled)
    ));
    assert_eq!(first.snapshot().phase, SessionPhase::Idle);
}

#[tokio::test]
async fn manual_skill_survives_a_question_checkpoint_and_rejected_replacement() {
    struct CheckSkill;
    impl ModelProvider for CheckSkill {
        fn stream(&self, request: ModelRequest, _: CancellationToken) -> ModelStream {
            assert!(
                request
                    .instructions
                    .unwrap()
                    .contains("Use frozen instructions for crates.")
            );
            Box::pin(futures_util::stream::iter([Ok(ModelEvent::Completed(
                reply(),
            ))]))
        }
    }

    let directory = tempfile::tempdir().unwrap();
    let root = WorkspaceRoot::new(directory.path()).unwrap();
    let database = directory.path().join("sessions.sqlite");
    let skill = directory.path().join(".claude/skills/verify");
    std::fs::create_dir_all(&skill).unwrap();
    std::fs::write(
        skill.join("SKILL.md"),
        "---\ndisable-model-invocation: true\n---\nUse frozen instructions for $ARGUMENTS.\n",
    )
    .unwrap();
    let handle = open(&root, &database, [question()].into());
    let command = crate::parse_skill_command("/skill verify crates")
        .unwrap()
        .unwrap();
    let CommandResult::WaitingForAnswer(question) =
        handle.try_submit(command).unwrap().wait().await.unwrap()
    else {
        panic!("expected a question");
    };
    let command = crate::parse_skill_command("/skill missing")
        .unwrap()
        .unwrap();
    assert!(matches!(
        handle.try_submit(command),
        Err(RuntimeError::WaitingForAnswer)
    ));
    assert!(matches!(
        handle.snapshot().phase,
        SessionPhase::WaitingForAnswer(_)
    ));
    drop(handle);

    std::fs::remove_file(skill.join("SKILL.md")).unwrap();
    let handle = open_with_provider(&root, Arc::new(CheckSkill), Some(&database));
    let answer = AnswerQuestion {
        question_id: question.id,
        answer: QuestionAnswer::Text("Yes".into()),
    };
    let result = handle
        .answer_question(answer)
        .unwrap()
        .wait()
        .await
        .unwrap();
    assert!(matches!(result, CommandResult::Completed { .. }));
}

#[tokio::test]
async fn restore_question_without_ui_and_reject_a_stale_answer_to_the_next_question() {
    let directory = tempfile::tempdir().unwrap();
    let root = WorkspaceRoot::new(directory.path()).unwrap();
    let database = directory.path().join("sessions.sqlite");
    let handle = open(&root, &database, [question()].into());
    let listener = handle.subscribe();
    let turn = handle.send_message("First".into()).unwrap();
    drop(listener);
    let CommandResult::WaitingForAnswer(first) = turn.wait().await.unwrap() else {
        panic!("expected a question");
    };
    assert_eq!(first.id, QuestionId(1));
    assert_eq!(
        handle.snapshot().phase,
        SessionPhase::WaitingForAnswer(first.clone())
    );
    drop(handle);

    let handle = open(&root, &database, [reply()].into());
    let mut events = handle.subscribe();
    let snapshot = handle.snapshot();
    assert_eq!(
        snapshot.phase,
        SessionPhase::WaitingForAnswer(first.clone())
    );
    let answer = AnswerQuestion {
        question_id: first.id,
        answer: QuestionAnswer::Text("Yes".into()),
    };
    assert_eq!(
        handle
            .answer_question(answer.clone())
            .unwrap()
            .wait()
            .await
            .unwrap(),
        CommandResult::Completed {
            text: Some("Done".into()),
            finish_reason: agentor_protocol::FinishReason::Stop
        }
    );
    let event = loop {
        let event = events.recv().await.unwrap();
        if event.kind == SessionEventKind::QuestionAnswered {
            break event;
        }
    };
    assert!(event.revision > snapshot.revision);
    assert_eq!(
        handle.snapshot().messages.as_slice(),
        [
            DialogueMessage::User("First".into()),
            DialogueMessage::Agent("Done".into())
        ]
    );
    drop(handle);

    let handle = open(&root, &database, [question()].into());
    let CommandResult::WaitingForAnswer(next) = handle
        .send_message("Second".into())
        .unwrap()
        .wait()
        .await
        .unwrap()
    else {
        panic!("expected a question");
    };
    assert_eq!(next.id, QuestionId(2));
    assert!(matches!(
        handle.answer_question(answer),
        Err(RuntimeError::InvalidAnswer(_))
    ));
}

/// Reads the JSON body of one HTTP request accepted by a test server.
fn http_request_json(stream: &mut std::net::TcpStream) -> serde_json::Value {
    use std::io::{BufRead, BufReader, Read};
    let mut reader = BufReader::new(stream);
    let mut length = 0;
    for line in reader.by_ref().lines() {
        let line = line.unwrap();
        if line.is_empty() {
            break;
        }
        if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
            length = value.trim().parse().unwrap_or(0);
        }
    }
    let mut body = vec![0; length];
    reader.read_exact(&mut body).unwrap();
    serde_json::from_slice(&body).unwrap()
}

/// Answers a Chat Completions request with reasoning, text and a normal stop.
fn sse_answer(stream: &mut std::net::TcpStream, reasoning: &str, text: &str) {
    use std::io::Write;
    let chunk = |delta: serde_json::Value| {
        format!(
            "data: {}\n\n",
            serde_json::json!({"choices":[{"index":0,"delta":delta}]})
        )
    };
    let mut body = String::new();
    if !reasoning.is_empty() {
        body.push_str(&chunk(serde_json::json!({"reasoning_content": reasoning})));
    }
    body.push_str(&chunk(serde_json::json!({"content": text})));
    body.push_str(
        "data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n",
    );
    write!(
        stream,
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
    .unwrap();
}

/// The reasoning a provider requires back is journaled with the conversation, so a
/// session reopened with a fresh adapter sends it again without any process memory.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn provider_reasoning_survives_reopening_the_session()
-> Result<(), Box<dyn std::error::Error>> {
    use agentor_model::OpenAiCompatible;
    async fn say(session: &SessionHandle, text: &str) -> Result<(), Box<dyn std::error::Error>> {
        // A failed assertion in the fixture leaves the request unanswered.
        let turn = tokio::time::timeout(
            Duration::from_secs(30),
            session.send_message(text.into())?.wait(),
        )
        .await?;
        assert!(matches!(turn?, CommandResult::Completed { .. }));
        Ok(())
    }
    let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
    let address = listener.local_addr()?;
    let server = std::thread::spawn(move || -> std::io::Result<()> {
        let assistants = |stream: &mut std::net::TcpStream| {
            http_request_json(stream)["messages"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|message| message["role"] == "assistant")
                .map(|message| {
                    message["reasoning_content"]
                        .as_str()
                        .unwrap_or("<absent>")
                        .to_owned()
                })
                .collect::<Vec<_>>()
        };
        let (mut stream, _) = listener.accept()?;
        assert!(assistants(&mut stream).is_empty());
        sse_answer(&mut stream, "first thoughts", "First answer");
        let (mut stream, _) = listener.accept()?;
        assert_eq!(assistants(&mut stream), ["first thoughts"]);
        sse_answer(&mut stream, "second thoughts", "Second answer");
        // Reopened from the journal: no adapter memory exists at this point.
        let (mut stream, _) = listener.accept()?;
        assert_eq!(
            assistants(&mut stream),
            ["first thoughts", "second thoughts"]
        );
        sse_answer(&mut stream, "", "Third answer");
        Ok(())
    });

    let dir = tempfile::tempdir()?;
    let root = WorkspaceRoot::new(dir.path())?;
    let database = dir.path().join("sessions.sqlite");
    let connect = || {
        Arc::new(
            OpenAiCompatible::new(&format!("http://{address}/v1"), None)
                .unwrap()
                .reasoning_replay(),
        )
    };
    let first = open_with_provider(&root, connect(), Some(&database));
    say(&first, "First").await?;
    say(&first, "Second").await?;
    drop(first);
    let reopened = open_with_provider(&root, connect(), Some(&database));
    say(&reopened, "Third").await?;
    assert_eq!(
        reopened
            .snapshot()
            .messages
            .iter()
            .filter(|message| matches!(message, DialogueMessage::Agent(_)))
            .count(),
        3
    );
    drop(reopened);
    server.join().map_err(|_| "fixture server failed")??;
    Ok(())
}
