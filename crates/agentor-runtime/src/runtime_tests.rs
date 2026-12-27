use crate::test_support::{fixture_environment, fixture_tape};
use std::collections::VecDeque;
use std::time::Duration;

use agentor_model::{
    AssistantMessage, FinishReason, Message, ModelEvent, ModelRequest, ModelResponse, ModelStream,
    ToolCall,
};
use agentor_protocol::{
    DialogueMessage, DialoguePayload, Payload, QuestionAnswer, QuestionId, Record, TaskProjection,
    TaskState, TasksPayload, TimelineUpdate, TurnOutcome,
};
use agentor_workspace::WorkspaceRoot;

use super::*;

#[cfg(unix)]
const OUTDATED: &str = "Files changed after you last read them: [\"fixture.txt\"]";

/// A tool result without the request status the session adds to the last message.
fn without_status(content: &str) -> &str {
    content
        .split_once("\n\n[Agentor status")
        .map_or(content, |(content, _)| content)
}

struct Script(Mutex<VecDeque<ModelResponse>>);

/// The accepted dialogue a client shows now.
fn messages(session: &SessionHandle) -> Vec<DialogueMessage> {
    session.transcript().expect("transcript").messages()
}

/// Every state the records report for a task, in order.
fn task_states(session: &SessionHandle, key: crate::tasks::TaskKey) -> Vec<TaskState> {
    let mut states = vec![];
    for record in records(session) {
        if let Payload::Tasks(TasksPayload::Saved(saved)) = record.payload
            && let Some(task) = saved.tasks.iter().find(|task| task.id == key.identity())
            && states.last() != Some(&task.status)
        {
            states.push(task.status);
        }
    }
    states
}

fn records(session: &SessionHandle) -> Vec<Record> {
    session
        .timeline(RecordSeq(0))
        .expect("records of the session")
        .records
}

/// Follows the session until its state matches.
async fn until(session: &SessionHandle, mut matches: impl FnMut(&SessionState) -> bool) {
    let mut updates = session.subscribe().expect("subscription");
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let state = match updates.recv().await.expect("updates") {
                Some(TimelineUpdate::Timeline(timeline)) => timeline.state,
                Some(TimelineUpdate::State(state)) => *state,
                Some(_) => continue,
                None => panic!("the session closed"),
            };
            if matches(&state) {
                break;
            }
        }
    })
    .await
    .expect("the state in time");
}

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
    let session = open_with_provider(&root, provider.clone(), false);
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
        messages(&session)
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
        false,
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
        false,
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
                            serde_json::from_str(without_status(&t.content)).ok()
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
    let session = open_with_provider(&root, provider.clone(), false);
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
    let turn = session.send_message("start".into())?;
    for expected in ["wait1", "wait2"] {
        until(&session, |state| {
            state
                .active_tool
                .as_ref()
                .is_some_and(|tool| tool.id == expected)
        })
        .await;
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
    assert_eq!(
        messages(&session)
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
    let session = open(&root, [question(), reply(), reply()].into());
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
    let reopened = open(&root, VecDeque::new());
    assert!(
        messages(&reopened)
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
    let session = open_with_provider(&root, provider.clone(), false);
    session.set_permission_mode(agentor_core::PermissionMode::Bypass)?;
    session.send_message("start".into())?.wait().await?;
    let key = session.task_key(TaskType::Process, 0)?.unwrap();
    let outcome = session.wait_process(key).await?.unwrap();
    assert!(matches!(&*outcome, crate::tasks::TaskOutcome::Failed(data) if data["exit_code"]==7));
    until(&session, |state| {
        state
            .tasks
            .iter()
            .any(|task| task.id == key.identity() && task.status == TaskState::Failed)
    })
    .await;
    assert_eq!(
        task_states(&session, key),
        [TaskState::Queued, TaskState::Running, TaskState::Failed]
    );
    session.send_message("check".into())?.wait().await?;
    let requests = provider.0.lock().unwrap();
    assert!(requests[2].messages.last().is_some_and(|m| matches!(m,
        Message::User { content } if content.contains("Background processes:") && content.contains("\"exit_code\":7") && content.contains("\"success\":false"))));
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
            continuation: None,
        },
        finish_reason: FinishReason::ToolCalls,
        usage: None,
    }
}

#[tokio::test]
async fn task_outcome_is_recorded_before_the_terminal_update()
-> Result<(), Box<dyn std::error::Error>> {
    use crate::saved_sessions::{ExternalActionKind, ExternalActionStatus};
    let dir = tempfile::tempdir()?;
    let root = WorkspaceRoot::new(dir.path())?;
    let session = open(&root, VecDeque::new());
    session.start_workflow_check("missing.toml".into())?;
    until(&session, |state| state.tasks[0].status.is_terminal()).await;
    let actions = saved_sessions(dir.path())?.external_actions(&SessionId::new("fixture")?)?;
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
            continuation: None,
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
            continuation: None,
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
                        continuation: None,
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
                    2 => {
                        // The earlier read is named, not rewritten.
                        assert!(find("first-edit").contains(OUTDATED));
                        assert!(find("old").contains("version-alpha"));
                        read("middle")
                    }
                    3 => {
                        assert!(find("middle").contains("version-beta"));
                        assert!(!find("middle").contains(OUTDATED));
                        edit("second-edit", "version-beta", "version-gamma")
                    }
                    4 => {
                        assert!(find("second-edit").contains(OUTDATED));
                        read("current")
                    }
                    5 => {
                        assert!(!find("current").contains(OUTDATED));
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
                        let check: Value =
                            serde_json::from_str(without_status(find("check"))).unwrap();
                        model_tool("wait", "process_wait", json!({"id":check["id"]}))
                    }
                    7 | 8 => {
                        let check = find("wait");
                        assert!(check.contains(FAILURE));
                        if let Ok(data) = serde_json::from_str::<Value>(check) {
                            assert_eq!(data["exit_code"], 7);
                        } else {
                            assert!(check.lines().any(|line| line.starts_with("exit 7 (")));
                        }
                        assert!(find("current").contains("version-gamma"));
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
    let session = Session::new(
        "p1-fixture".into(),
        "Verify every change.".into(),
        crate::test_support::definitions_for(policy, editing.format)?,
    )
    .with_model_limits(
        std::num::NonZeroU32::new(16_384),
        std::num::NonZeroU32::new(512),
    );
    crate::test_support::save_dialogue(
        dir.path(),
        &[
            Message::User {
                content: RULE.into(),
            },
            Message::Assistant(AssistantMessage {
                content: Some("OBSOLETE_P1_PADDING ".repeat(3_500)),
                tool_calls: vec![],
                continuation: None,
            }),
        ],
    );
    let handle = SessionHandle::from_parts(
        session,
        provider.clone(),
        Workspace::new(&root)?,
        policy,
        editing,
        Some(fixture_tape(dir.path())),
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
        messages(&handle)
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
    let session = open_with_provider(&root, provider.clone(), false);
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
        messages(&session)
            .iter()
            .filter(|message| matches!(message, DialogueMessage::User(_)))
            .count(),
        1
    );
}

#[tokio::test]
async fn completion_gate_rejects_stale_checks_after_workspace_and_artifact_changes() {
    use crate::session_store::{ExternalActionKind, ExternalActionStatus};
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
        let history = FileHistory::open(
            dir.path().join("history.db"),
            dir.path().join("versions.db"),
            agentor_storage::HistoryWorkspaceId::new("fixture").unwrap(),
        )
        .unwrap();
        let policy = tools::read_only_policy();
        let editing = Editing::default();
        struct MutationScript {
            operation: &'static str,
            directory: PathBuf,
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
                                Some(without_status(&result.content))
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
                        let mut scope = crate::session_store::ExternalActions::new(fixture_tape(
                            &self.directory,
                        ));
                        scope.set_goal(agentor_core::GoalId(1), agentor_core::GoalRevision(1));
                        let check = scope
                            .begin(
                                ExternalActionKind::Exec,
                                agentor_protocol::CommandExecution::Foreground,
                                None,
                            )
                            .unwrap();
                        let id = check.number();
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
                            matches!(req.messages.last(), Some(Message::Steering { content, .. })
                                if content.contains("Harness control:") && content.contains("interim report"))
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
            directory: dir.path().to_path_buf(),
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
            Some(fixture_tape(dir.path())),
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
        assert_eq!(fixture_tape(dir.path()).goal().unwrap(), Some(goal));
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
    let session = open_with_provider(&root, provider.clone(), false);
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
        let session = open_with_provider(&root, provider.clone(), true);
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
            open_with_provider(&root, provider.clone(), true)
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
            open_with_provider(&root, provider.clone(), true)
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
        let session = open_with_provider(&root, provider.clone(), false);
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
async fn model_maintains_a_saved_goal_across_compaction_and_reopen()
-> Result<(), Box<dyn std::error::Error>> {
    use serde_json::{Value, json};

    struct GoalScript {
        script: Script,
        root: WorkspaceRoot,
        observed: Mutex<Vec<(ModelRequest, Option<GoalSnapshot>)>>,
    }

    impl ModelProvider for GoalScript {
        fn stream(&self, request: ModelRequest, cancellation: CancellationToken) -> ModelStream {
            let saved = fixture_tape(self.root.as_path()).goal().unwrap();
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
            continuation: None,
        },
        finish_reason: FinishReason::ToolCalls,
        usage: None,
    };
    let dir = tempfile::tempdir()?;
    let root = WorkspaceRoot::new(dir.path())?;
    use crate::session_store::{ExternalActionKind, ExternalActionStatus};
    let tape = fixture_tape(dir.path());
    let record = |revision, exit: Option<i64>| -> Result<i64, Box<dyn std::error::Error>> {
        let mut scope = crate::session_store::ExternalActions::new(tape.clone());
        scope.set_goal(
            agentor_core::GoalId(1),
            agentor_core::GoalRevision(revision),
        );
        let attempt = scope.begin(
            ExternalActionKind::Exec,
            agentor_protocol::CommandExecution::Foreground,
            None,
        )?;
        let id = attempt.number();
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
    let provider = Arc::new(GoalScript {
        root: root.clone(),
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
    let session = open_with_provider(&root, provider.clone(), true);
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
    session.generate_compaction(NonZeroUsize::MIN).await?;
    assert_eq!(
        records(&session).last().map(|record| record.kind),
        Some(agentor_protocol::RecordKind::CompactionInstalled)
    );
    assert!(!updates.has_changed()?);
    drop(session);

    let session = open_with_provider(&root, provider.clone(), true);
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
    use crate::session_store::{ExternalActionKind, ExternalActionStatus};
    use serde_json::json;

    let dir = tempfile::tempdir()?;
    let root = WorkspaceRoot::new(dir.path())?;
    let provider = Arc::new(Script(Mutex::default()));
    let session = open_with_provider(&root, provider.clone(), true);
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
    let actions = crate::session_store::ExternalActions::new(fixture_tape(dir.path())).actions()?;
    let passed = actions
        .iter()
        .rfind(|action| action.kind == ExternalActionKind::Shell)
        .unwrap();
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
            call("verify", serde_json::from_value(json!({"action":"verify", "id":goal.id, "revision":goal.revision, "passed":true, "evidence":"result.txt contains ready", "check_ids":[passed.number()]}))?),
            call("finish", serde_json::from_value(json!({"action":"complete", "id":goal.id, "revision":goal.revision}))?),
        ], continuation: None, },
        finish_reason: FinishReason::ToolCalls, usage: None,
    }, reply()]);
    let session = open_with_provider(&root, provider, true);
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
async fn the_tape_records_a_queued_turn_and_its_continuation_without_replaying_them()
-> Result<(), Box<dyn std::error::Error>> {
    use crate::saved_sessions::{ExternalActionKind, ExternalActionStatus};
    use agentor_protocol::AnswerQuestion;

    let dir = tempfile::tempdir()?;
    let root = WorkspaceRoot::new(dir.path())?;
    let session = open(&root, VecDeque::from([question(), reply()]));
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
    let saved = saved_sessions(dir.path())?;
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

fn open(root: &WorkspaceRoot, responses: VecDeque<ModelResponse>) -> SessionHandle {
    open_with_provider(root, Arc::new(Script(Mutex::new(responses))), true)
}

/// Read access to the fixture sessions of `directory`.
fn saved_sessions(
    directory: &std::path::Path,
) -> Result<crate::saved_sessions::SavedSessions, agentor_workspace::WorkspaceRootError> {
    crate::saved_sessions::SavedSessions::new(directory, fixture_environment(directory))
}

/// A fixture session: saved on the tape of its project, or in memory.
fn open_with_provider(
    root: &WorkspaceRoot,
    provider: Arc<dyn ModelProvider>,
    saved: bool,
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
        saved.then(|| fixture_tape(root.as_path())),
        None,
    )
    .unwrap()
}

#[test]
fn rejects_empty_goals_without_changing_the_session() -> Result<(), Box<dyn std::error::Error>> {
    let dir = tempfile::tempdir()?;
    let root = WorkspaceRoot::new(dir.path())?;
    let session = open_with_provider(&root, Arc::new(Script(Mutex::new(VecDeque::new()))), false);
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

    /// Answers only once the replacement is queued: otherwise the turn can
    /// finish on the first model before the switch is asked for.
    struct First {
        started: Arc<tokio::sync::Notify>,
        queued: Arc<tokio::sync::Notify>,
    }
    impl ModelProvider for First {
        fn stream(&self, request: ModelRequest, _: CancellationToken) -> ModelStream {
            self.started.notify_one();
            assert_eq!(request.model, "script");
            let queued = Arc::clone(&self.queued);
            futures_util::stream::once(async move {
                queued.notified().await;
                Ok(ModelEvent::Completed(model_tool(
                    "read-1",
                    "read",
                    json!({"path": "fixture.txt"}),
                )))
            })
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
    let started = Arc::new(tokio::sync::Notify::new());
    let queued = Arc::new(tokio::sync::Notify::new());
    let session = open_with_provider(
        &root,
        Arc::new(First {
            started: Arc::clone(&started),
            queued: Arc::clone(&queued),
        }),
        true,
    );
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
        Some(fixture_tape(dir.path())),
        None,
    )?;
    session.queue_model(replacement.prepared_model()?)?;
    queued.notify_one();
    let outcome = turn.await?;
    assert!(outcome.is_ok(), "active turn failed: {outcome:?}");
    outcome?;
    let mut restored = Session::new("large".into(), String::new(), Vec::new());
    SessionLog::restore(fixture_tape(dir.path()), &mut restored)?;
    assert_eq!(restored.model(), "large");
    assert_eq!(
        restored.goal().map(|goal| goal.snapshot().spec.outcome),
        Some("Switch without stopping".into())
    );
    assert!(restored.history()?.iter().any(|message| matches!(message, Message::Assistant(assistant) if assistant.content.as_deref() == Some("Done"))));
    Ok(())
}

struct Stalled(Mutex<Option<tokio::sync::oneshot::Sender<()>>>);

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
        },
        id: SessionId::new("unrelated-session").unwrap(),
        history: None,
        environment: None,
    };
    let session = runtime
        .open_session_with_mailbox(options, mailbox, || Ok(()))
        .unwrap();
    assert_eq!(session.state().agent_id.as_deref(), Some("actual-agent"));
    assert_eq!(
        session.state().session_id.as_deref(),
        Some("unrelated-session")
    );
    let (key, _) = session.start_workflow_check("missing.toml".into()).unwrap();
    until(&session, |state| {
        assert_eq!(state.agent_id.as_deref(), Some("actual-agent"));
        state.tasks[0].status.is_terminal()
    })
    .await;
    assert_eq!(
        task_states(&session, key),
        [TaskState::Queued, TaskState::Running, TaskState::Failed]
    );
    assert_eq!(session.state().tasks[0].status, TaskState::Failed);
}

#[tokio::test]
async fn cancellation_and_late_observations_do_not_regress_task_projections() {
    let directory = tempfile::tempdir().unwrap();
    let root = WorkspaceRoot::new(directory.path()).unwrap();
    let (ready, start) = tokio::sync::oneshot::channel();
    let session = open_with_provider(&root, Arc::new(Stalled(Mutex::new(Some(ready)))), false);
    let (key, handle) = session.start_background_prompt("stall").unwrap();
    assert_eq!(session.state().tasks[0].status, TaskState::Queued);
    start.await.unwrap();
    assert_eq!(session.cancel_task(key).unwrap(), CancelOutcome::Requested);
    assert_eq!(
        handle.wait().await.status(),
        agentor_tasks::TaskStatus::Cancelled
    );
    until(&session, |state| state.tasks[0].status.is_terminal()).await;
    assert_eq!(
        task_states(&session, key),
        [
            TaskState::Queued,
            TaskState::Running,
            TaskState::Cancelling,
            TaskState::Cancelled,
        ]
    );
    let terminal = session.state();
    session
        .inner
        .view
        .observe_task(key, agentor_tasks::TaskStatus::Running, true);
    assert_eq!(session.state(), terminal);
    let (queued, _) = session.start_background_prompt("never started").unwrap();
    session.cancel_task(queued).unwrap();
    until(&session, |state| state.tasks[1].status.is_terminal()).await;
    assert_eq!(
        task_states(&session, queued),
        [TaskState::Queued, TaskState::Cancelled]
    );
    assert_eq!(session.state().tasks.len(), 2);
}

#[tokio::test]
async fn task_queries_filter_by_family_and_preserve_submission_order() {
    let directory = tempfile::tempdir().unwrap();
    let root = WorkspaceRoot::new(directory.path()).unwrap();
    let session = open_with_provider(&root, Arc::new(Script(Mutex::default())), false);
    let (first, _) = session.start_workflow_check("first.toml".into()).unwrap();
    let (prompt, _) = session.start_background_prompt("text").unwrap();
    let (last, _) = session.start_workflow_check("last.toml".into()).unwrap();
    for key in [first, prompt, last] {
        session.cancel_task(key).unwrap();
    }
    assert_eq!(
        session
            .state()
            .tasks
            .iter()
            .map(|task| task.id)
            .collect::<Vec<_>>(),
        [first.identity(), prompt.identity(), last.identity()]
    );
    let checks = session.tasks_by_type(TaskType::WorkflowCheck).unwrap();
    assert_eq!(
        checks.iter().map(|task| task.key).collect::<Vec<_>>(),
        [first, last]
    );
    assert!(
        session
            .tasks_by_type(TaskType::Compaction)
            .unwrap()
            .is_empty()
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
        false,
    );
    session
        .send_message("one".into())
        .unwrap()
        .wait()
        .await
        .unwrap();
    let mut lagged = session.subscribe().unwrap();
    assert!(matches!(
        lagged.recv().await,
        Ok(Some(TimelineUpdate::Timeline(_)))
    ));
    let (prompt, _) = session.start_background_prompt("text").unwrap();
    let (compaction, _) = session.start_compaction(NonZeroUsize::MIN).unwrap();
    assert_eq!(prompt.local_number(), compaction.local_number());
    assert_ne!(prompt.identity(), compaction.identity());
    until(&session, |state| {
        state.tasks.iter().all(|task| task.status.is_terminal())
    })
    .await;
    for _ in 0..65 {
        let (key, _) = session.start_workflow_check("unused.toml".into()).unwrap();
        session.cancel_task(key).unwrap();
    }
    until(&session, |state| {
        state.tasks.iter().all(|task| task.status.is_terminal())
    })
    .await;
    // The slow subscriber gets every record, then only the latest state.
    let head = records(&session).last().unwrap().session.seq;
    let mut seen = RecordSeq(0);
    let state = loop {
        match lagged.recv().await.unwrap().unwrap() {
            TimelineUpdate::Record(record) => {
                assert!(record.session.seq > seen);
                seen = record.session.seq;
            }
            TimelineUpdate::State(state) => break *state,
            other => panic!("expected records, then the state: {other:?}"),
        }
    };
    assert_eq!(seen, head);
    assert!(lagged.try_recv().unwrap().is_none());
    let tasks: Vec<_> = state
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
    assert_eq!(state, session.state());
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
        false,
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
    let scoped = session
        .execute_turn(command, &CancellationToken::new())
        .await
        .unwrap();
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
            false,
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
    let listener = session.subscribe().unwrap();
    let first = session.submit(SessionCommand::Send("one".into())).unwrap();
    let second = session.submit(SessionCommand::Send("two".into())).unwrap();
    assert_eq!(session.state().queued_commands, [first.id(), second.id()]);
    assert!(matches!(
        runtime.close_session(&session),
        Err(RuntimeError::Busy)
    ));
    drop((listener, first, second, session));
    let session = runtime.session(root.as_path(), &id).unwrap();
    let shared = session.runtime();
    drop(runtime);
    assert_eq!(session.state().session_id.as_deref(), Some("fixture"));
    let mut completed = 0;
    let mut updates = session.subscribe().unwrap();
    while completed < 2 {
        let update = tokio::time::timeout(Duration::from_secs(5), updates.recv())
            .await
            .unwrap()
            .unwrap()
            .expect("a live update");
        let records = match update {
            TimelineUpdate::Timeline(timeline) => timeline.records,
            TimelineUpdate::Record(record) => vec![*record],
            _ => vec![],
        };
        completed += records
            .iter()
            .filter(|record| {
                matches!(
                    &record.payload,
                    Payload::Turn(agentor_protocol::TurnPayload::Ended(ended))
                        if ended.outcome == TurnOutcome::Completed
                )
            })
            .count();
    }
    until(&session, |state| state.active_command.is_none()).await;
    assert_eq!(
        messages(&session),
        [
            DialogueMessage::User("one".into()),
            DialogueMessage::Agent("Done".into()),
            DialogueMessage::User("two".into()),
            DialogueMessage::Agent("Done".into())
        ]
    );
    assert!(session.state().queued_commands.is_empty());
    assert_eq!(session.state().active_command, None);
    shared.close_session(&session).unwrap();
    assert!(session.runtime().session(root.as_path(), &id).is_none());
}

#[tokio::test]
async fn cancelled_waiters_finish_before_a_stalled_head() {
    let directory = tempfile::tempdir().unwrap();
    let root = WorkspaceRoot::new(directory.path()).unwrap();
    let (ready, start) = tokio::sync::oneshot::channel();
    let session = open_with_provider(&root, Arc::new(Stalled(Mutex::new(Some(ready)))), false);
    let head = session.submit(SessionCommand::Send("wait".into())).unwrap();
    start.await.unwrap();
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
    assert_eq!(session.state().active_command, Some(head.id()));
    assert!(session.state().queued_commands.is_empty());
    assert!(session.cancel_command(head.id()));
    assert!(matches!(head.wait().await, Err(RuntimeError::Cancelled)));
    until(&session, |state| state.active_command.is_none()).await;
    assert_eq!(session.state().phase, SessionPhase::Idle);
}

#[tokio::test]
async fn queued_commands_validate_against_the_latest_question() {
    use crate::saved_sessions::{ExternalActionKind, ExternalActionStatus};

    let directory = tempfile::tempdir().unwrap();
    let root = WorkspaceRoot::new(directory.path()).unwrap();
    let session = open_with_provider(
        &root,
        Arc::new(Script(Mutex::new([question(), reply()].into()))),
        true,
    );
    let first = session.send_message("one".into()).unwrap();
    let rejected = session.submit(SessionCommand::Send("two".into())).unwrap();
    let answered = session
        .submit(SessionCommand::Answer(AnswerQuestion {
            question_id: QuestionId(1),
            answer: QuestionAnswer::Text("yes".into()),
        }))
        .unwrap();
    let saved = saved_sessions(root.as_path()).unwrap();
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
    assert!(session.state().queued_commands.is_empty());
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
        .find(|action| Some(&action.id) == continued.parent_id.as_ref())
        .unwrap();
    assert_eq!(admission.kind, ExternalActionKind::QueuedTurn);
    assert_eq!(admission.command_id, continued.command_id);
}

#[test]
fn changing_mode_does_not_reauthorize_a_prepared_local_command() {
    let directory = tempfile::tempdir().unwrap();
    let root = WorkspaceRoot::new(directory.path()).unwrap();
    let session = open_with_provider(&root, Arc::new(Script(Mutex::new(VecDeque::new()))), false);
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
    session
        .set_permission_mode(PermissionMode::ReadOnly)
        .unwrap();
    assert_eq!(session.permissions().subscribe().snapshot().len(), 1);
    drop(command);
    assert!(session.permissions().subscribe().snapshot().is_empty());
    assert!(
        session
            .prepare_local_command(crate::process::LocalCommand::direct(
                "unused".into(),
                Vec::new(),
            ))
            .is_err()
    );
}

#[tokio::test]
async fn mode_changes_before_the_next_tool_of_the_same_response() {
    use serde_json::json;

    let dir = tempfile::tempdir().unwrap();
    let root = WorkspaceRoot::new(dir.path()).unwrap();
    let batch = || {
        let mut batch = question();
        batch.message.tool_calls.extend(
            model_tool(
                "write-after-answer",
                "write",
                json!({"path":"fixture.txt", "text":"changed"}),
            )
            .message
            .tool_calls,
        );
        batch
    };
    for (initial, selected, writes) in [
        (PermissionMode::ReadWrite, PermissionMode::ReadOnly, false),
        (PermissionMode::ReadOnly, PermissionMode::ReadWrite, true),
    ] {
        let session = open_with_provider(
            &root,
            Arc::new(Script(Mutex::new([batch(), reply()].into()))),
            false,
        );
        session.set_permission_mode(initial).unwrap();
        assert!(matches!(
            session
                .send_message("Start".into())
                .unwrap()
                .wait()
                .await
                .unwrap(),
            CommandResult::WaitingForAnswer(_)
        ));
        session.set_permission_mode(selected).unwrap();
        session
            .answer_question(AnswerQuestion {
                question_id: QuestionId(1),
                answer: QuestionAnswer::Text("yes".into()),
            })
            .unwrap()
            .wait()
            .await
            .unwrap();
        assert_eq!(dir.path().join("fixture.txt").exists(), writes);
    }
}

impl ModelProvider for Stalled {
    fn stream(&self, _: ModelRequest, _: CancellationToken) -> ModelStream {
        self.0.lock().unwrap().take().unwrap().send(()).unwrap();
        Box::pin(futures_util::stream::pending())
    }
}

#[tokio::test]
async fn recovery_resumes_suspended_model_but_not_explicit_stop() {
    for suspend in [true, false] {
        let directory = tempfile::tempdir().unwrap();
        let root = WorkspaceRoot::new(directory.path()).unwrap();
        let (ready, start) = tokio::sync::oneshot::channel();
        let first = open_with_provider(&root, Arc::new(Stalled(Mutex::new(Some(ready)))), true);
        let turn = first
            .try_submit_foreground(SessionCommand::Send("Continue this".into()))
            .unwrap();
        tokio::time::timeout(Duration::from_secs(5), start)
            .await
            .unwrap()
            .unwrap();
        if suspend {
            SessionHandle::shutdown_tasks(std::slice::from_ref(&first), Duration::from_secs(5))
                .await
                .unwrap();
        } else {
            turn.cancel();
        }
        assert!(matches!(turn.wait().await, Err(RuntimeError::Cancelled)));
        drop(first);

        let reopened =
            open_with_provider(&root, Arc::new(Script(Mutex::new([reply()].into()))), true);
        let resumed = reopened.try_resume_interrupted().unwrap();
        if suspend {
            assert!(matches!(
                resumed.unwrap().wait().await.unwrap(),
                CommandResult::Completed { .. }
            ));
            assert_eq!(messages(&reopened).len(), 2, "do not duplicate the prompt");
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
    let first = open_with_provider(&root, Arc::new(Stalled(Mutex::new(Some(ready)))), false);
    let second = open_with_provider(&root, Arc::new(Script(Mutex::new([reply()].into()))), false);
    let first_turn = first.send_message("Wait".into()).unwrap();
    tokio::time::timeout(Duration::from_secs(5), start)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(first.state().phase, SessionPhase::Running);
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
    assert_eq!(first.state().phase, SessionPhase::Idle);
}

#[tokio::test]
async fn manual_skill_survives_a_question_checkpoint_and_rejected_replacement() {
    struct CheckSkill;
    impl ModelProvider for CheckSkill {
        fn stream(&self, request: ModelRequest, _: CancellationToken) -> ModelStream {
            // The activated text accompanies the user message, not the instructions.
            assert!(request.messages.iter().any(|message| matches!(message,
                Message::User { content } if content.contains("Use frozen instructions for crates."))));
            Box::pin(futures_util::stream::iter([Ok(ModelEvent::Completed(
                reply(),
            ))]))
        }
    }

    let directory = tempfile::tempdir().unwrap();
    let root = WorkspaceRoot::new(directory.path()).unwrap();
    let skill = directory.path().join(".claude/skills/verify");
    std::fs::create_dir_all(&skill).unwrap();
    std::fs::write(
        skill.join("SKILL.md"),
        "---\ndisable-model-invocation: true\n---\nUse frozen instructions for $ARGUMENTS.\n",
    )
    .unwrap();
    let handle = open(&root, [question()].into());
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
        handle.state().phase,
        SessionPhase::WaitingForAnswer(_)
    ));
    drop(handle);

    std::fs::remove_file(skill.join("SKILL.md")).unwrap();
    let handle = open_with_provider(&root, Arc::new(CheckSkill), true);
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
    let handle = open(&root, [question()].into());
    let listener = handle.subscribe().unwrap();
    let turn = handle.send_message("First".into()).unwrap();
    drop(listener);
    let CommandResult::WaitingForAnswer(first) = turn.wait().await.unwrap() else {
        panic!("expected a question");
    };
    assert_eq!(first.id, QuestionId(1));
    assert_eq!(
        handle.state().phase,
        SessionPhase::WaitingForAnswer(first.clone())
    );
    drop(handle);

    let handle = open(&root, [reply()].into());
    assert_eq!(
        handle.state().phase,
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
    assert!(records(&handle).iter().any(|record| matches!(
        record.payload,
        Payload::Dialogue(DialoguePayload::QuestionAnswered(_))
    )));
    assert_eq!(
        messages(&handle),
        [
            DialogueMessage::User("First".into()),
            DialogueMessage::Agent("Done".into())
        ]
    );
    drop(handle);

    let handle = open(&root, [question()].into());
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

/// The reasoning a provider requires back is saved with the conversation, so a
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
        // Reopened from the tape: no adapter memory exists at this point.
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
    let connect = || {
        Arc::new(
            OpenAiCompatible::new(&format!("http://{address}/v1"), None)
                .unwrap()
                .reasoning_replay(),
        )
    };
    let first = open_with_provider(&root, connect(), true);
    say(&first, "First").await?;
    say(&first, "Second").await?;
    drop(first);
    let reopened = open_with_provider(&root, connect(), true);
    say(&reopened, "Third").await?;
    assert_eq!(
        messages(&reopened)
            .iter()
            .filter(|message| matches!(message, DialogueMessage::Agent(_)))
            .count(),
        3
    );
    drop(reopened);
    server.join().map_err(|_| "fixture server failed")??;
    Ok(())
}
