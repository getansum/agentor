use std::{
    error::Error,
    fs,
    io::Write,
    process::{Child, Command},
    thread,
    time::{Duration, Instant},
};

use agentor_core::{
    DeletionPolicy, Goal, GoalSpec, PermissionMode, PermissionPolicy, WorkspaceTrust,
};
use agentor_model::{CancellationToken, ToolCall};
use serde_json::json;

use super::*;
use crate::{
    Workspace,
    permissions::PermissionRequests,
    process::LocalCommand,
    saved_sessions::SavedSessions,
    tools::{Dispatcher, ToolOutput},
};

const CRASH_TEST_DIRECTORY: &str = "AGENTOR_TEST_EXTERNAL_ACTION_CRASH_DIR";

#[test]
fn legacy_project_check_is_read_only_metadata() -> Result<(), Box<dyn Error>> {
    let directory = tempfile::tempdir()?;
    let journal = Journal::open(
        directory.path().join("sessions.db"),
        "owner",
        WorkspaceRoot::new(directory.path())?,
    )?;
    let scope = journal.operation_scope();
    let mut saved = serde_json::to_value(scope.intent(
        ExternalActionKind::Shell,
        CommandExecution::Foreground,
        None,
    ))?;
    assert!(saved.get("project_check").is_none());
    saved["project_check"] = json!({"name":"legacy","criteria":[0]});
    let intent: Intent = serde_json::from_value(saved.clone())?;
    assert_eq!(intent.project_check.as_ref(), saved.get("project_check"));
    assert!(serde_json::to_value(intent)?.get("project_check").is_none());
    Ok(())
}

#[test]
fn worker_questions_require_proven_successful_continuations() -> Result<(), Box<dyn Error>> {
    use ExternalActionStatus::*;
    use agentor_protocol::QuestionId;
    let directory = tempfile::tempdir()?;
    let journal = Journal::open(
        directory.path().join("sessions.db"),
        "owner",
        WorkspaceRoot::new(directory.path())?,
    )?;
    let mut goal = journal.operation_scope();
    goal.set_goal(GoalId(1), GoalRevision(1));
    let initial = goal.begin_agent("editor", None)?;
    let first = initial.id();
    initial.finish_worker(NeedsInput, None, Some(QuestionId(7)))?;
    goal.begin_agent("editor", None)?.finish(Completed)?;
    let parent = goal.unanswered_worker("editor", QuestionId(7))?;
    assert_eq!(parent.id, first);
    goal.begin_agent_continuation(&parent, QuestionId(7))?
        .finish(Cancelled)?;
    let second = goal.begin_agent_continuation(&parent, QuestionId(7))?;
    let second_id = second.id();
    second.finish_worker(NeedsInput, None, Some(QuestionId(8)))?;
    let mut reopened = journal.operation_scope();
    reopened.set_goal(GoalId(2), GoalRevision(1));
    reopened.begin_agent("editor", None)?.finish(Completed)?;
    reopened.set_goal(GoalId(1), GoalRevision(2));
    let open = reopened.unresolved_for_goal(GoalId(1))?;
    assert_eq!(
        open.iter().map(|attempt| attempt.id).collect::<Vec<_>>(),
        [second_id]
    );
    assert!(reopened.unresolved_for_goal(GoalId(2))?.is_empty());
    let parent = reopened.unanswered_worker("editor", QuestionId(8))?;
    reopened
        .begin_agent_continuation(&parent, QuestionId(8))?
        .finish(Completed)?;
    assert!(reopened.unresolved_for_goal(GoalId(1))?.is_empty());
    let lost = reopened.begin_agent("editor", None)?.id();
    let uncertain = reopened.begin_agent("editor", None)?;
    let uncertain_id = uncertain.id();
    uncertain.finish(EffectsUnconfirmed)?;
    let legacy = reopened.begin_agent("legacy", None)?;
    let legacy_id = legacy.id();
    legacy.finish(NeedsInput)?;
    reopened.begin_agent("editor", None)?.finish(Completed)?;
    assert_eq!(
        journal
            .unresolved_attempts()?
            .iter()
            .map(|attempt| attempt.id)
            .collect::<Vec<_>>(),
        [lost, uncertain_id, legacy_id]
    );
    assert!(reopened.unanswered_worker("legacy", QuestionId(8)).is_err());
    Ok(())
}

#[test]
fn write_effect_fixture() -> std::io::Result<()> {
    if let Some(directory) = std::env::var_os(CRASH_TEST_DIRECTORY) {
        let file = PathBuf::from(directory).join("effect.txt");
        writeln!(
            fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(file)?,
            "effect"
        )?;
    }
    Ok(())
}

fn session() -> Session {
    let mut session = Session::new(String::new(), String::new(), Vec::new());
    assert!(
        session
            .set_goal(Goal::new(
                GoalId(17),
                GoalSpec {
                    outcome: "Run a test command".into(),
                    constraints: Vec::new(),
                },
            ))
            .is_none()
    );
    session
}

#[test]
fn follow_up_delegation_does_not_inherit_a_closed_goal() -> Result<(), Box<dyn Error>> {
    let directory = tempfile::tempdir()?;
    let journal = Journal::open(
        directory.path().join("sessions.db"),
        "owner",
        WorkspaceRoot::new(directory.path())?,
    )?;
    let mut session = session();
    let active = journal.action_scope(&session, None, None);
    active
        .begin_agent("original", None)?
        .finish(ExternalActionStatus::Completed)?;
    let mut goal = Goal::from_snapshot(session.goal().unwrap().snapshot())?;
    goal.complete(goal.revision())?;
    session.set_goal(goal);
    let mut follow_up = journal.action_scope(&session, None, None);
    let turn = follow_up.begin_turn(false)?;
    follow_up
        .begin_agent("reviewer", None)?
        .finish(ExternalActionStatus::Completed)?;
    let review = follow_up.latest_agent("reviewer")?.unwrap();
    assert_eq!(review.parent_id, Some(turn.id()));
    assert_eq!(review.goal, None);
    assert_eq!(
        follow_up.latest_agent("original")?.unwrap().goal,
        Some((GoalId(17), GoalRevision(1)))
    );
    turn.finish(ExternalActionStatus::Completed)?;
    Ok(())
}

fn policy() -> PermissionPolicy {
    PermissionPolicy::new(
        PermissionMode::Bypass,
        DeletionPolicy::Deny,
        WorkspaceTrust::Undecided,
    )
}

fn read_actions(directory: &Path, id: &str) -> Result<Vec<ExternalAction>, Box<dyn Error>> {
    Ok(
        SavedSessions::new(directory, directory.join("sessions.db"))?
            .external_actions(&SessionId::new(id)?)?,
    )
}

#[tokio::test]
async fn crash_fixture() -> Result<(), Box<dyn Error>> {
    let Some(directory) = std::env::var_os(CRASH_TEST_DIRECTORY).map(PathBuf::from) else {
        return Ok(());
    };
    let root = WorkspaceRoot::new(&directory)?;
    let journal = Journal::open(directory.join("sessions.db"), "owner", root.clone())?;
    let mut scope = journal.action_scope(&session(), Some("executor"), Some(CommandId(24)));
    let _turn = scope.begin_turn(false)?;
    let _attempt = scope.begin(
        ExternalActionKind::Exec,
        CommandExecution::Foreground,
        Some("tool-1".into()),
    )?;

    let args = [
        "--exact",
        "journal::external_actions::tests::write_effect_fixture",
    ];
    let outcome = LocalCommand::direct(
        std::env::current_exe()?,
        args.into_iter().map(Into::into).collect(),
    )
    .run(
        root.as_path(),
        policy(),
        crate::process::Confirmation::NotProvided,
        CancellationToken::new(),
    )
    .await?;
    assert!(
        outcome.status.is_some_and(|status| status.success()),
        "{outcome:?}"
    );
    assert!(directory.join("effect.txt").exists(), "{outcome:?}");
    fs::write(directory.join("crash-boundary"), b"ready")?;
    std::future::pending().await
}

struct CrashChild(Child);

impl Drop for CrashChild {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
fn killed_after_external_effect_recovers_unknown_without_replaying() -> Result<(), Box<dyn Error>> {
    let directory = tempfile::tempdir()?;
    let root = directory.path();
    let mut child = CrashChild(
        Command::new(std::env::current_exe()?)
            .args([
                "--nocapture",
                "--exact",
                "journal::external_actions::tests::crash_fixture",
            ])
            .env(CRASH_TEST_DIRECTORY, root)
            .spawn()?,
    );
    let deadline = Instant::now() + Duration::from_secs(20);
    while !root.join("crash-boundary").exists() {
        assert!(
            child.0.try_wait()?.is_none(),
            "fixture exited before the crash boundary"
        );
        assert!(Instant::now() < deadline, "timed out waiting for fixture");
        thread::sleep(Duration::from_millis(20));
    }
    child.0.kill()?;
    assert!(!child.0.wait()?.success());

    let records = read_actions(root, "owner")?;
    let [turn, record] = records.as_slice() else {
        panic!("expected the turn and its command, got {records:?}")
    };
    assert_eq!(turn.kind, ExternalActionKind::Turn);
    assert_eq!(turn.status, ExternalActionStatus::OutcomeUnknown);
    assert_eq!(record.parent_id, Some(turn.id));
    assert_eq!(record.status, ExternalActionStatus::OutcomeUnknown);
    assert_eq!(record.executor.as_deref(), Some("executor"));
    assert_eq!(record.command_id, Some(24));
    assert_eq!(record.tool_call_id.as_deref(), Some("tool-1"));
    assert_eq!(record.goal, Some((GoalId(17), GoalRevision(1))));
    let other = tempfile::tempdir()?;
    let saved = SavedSessions::new(other.path(), root.join("sessions.db"))?;
    assert!(
        saved
            .external_actions(&SessionId::new("owner")?)?
            .is_empty()
    );
    assert!(read_actions(root, "other-session")?.is_empty());

    let journal = Journal::open(root.join("sessions.db"), "owner", WorkspaceRoot::new(root)?)?;
    assert_eq!(journal.unresolved_attempts()?, records);
    assert!(journal.restore(&mut session())?.is_none());
    assert_eq!(read_actions(root, "owner")?, records);
    assert_eq!(
        fs::read_to_string(root.join("effect.txt"))?.trim(),
        "effect"
    );
    Ok(())
}

#[tokio::test]
async fn background_outcome_is_durable_before_wait_returns() -> Result<(), Box<dyn Error>> {
    let directory = tempfile::tempdir()?;
    let root = directory.path();
    let journal = Journal::open(root.join("sessions.db"), "owner", WorkspaceRoot::new(root)?)?;
    let workspace = Workspace::new(root)?;
    let mut dispatcher = Dispatcher::new(&workspace, policy());
    dispatcher.attach_permissions(PermissionRequests::default());
    let mut scope = journal.action_scope(&session(), Some("owner"), Some(CommandId(9)));
    let turn = scope.begin_turn(false)?;
    dispatcher.set_external_actions(Some(scope));

    let ToolOutput::Data(started) = dispatcher
        .invoke(&ToolCall {
            id: "start".into(),
            name: "shell".into(),
            arguments: serde_json::from_value(json!({"script": "exit 7", "background": true}))?,
        })
        .await?
    else {
        panic!("expected a process ID")
    };
    let mut observer = Dispatcher::new(&workspace, policy());
    let wait = ToolCall {
        id: "wait".into(),
        name: "process_wait".into(),
        arguments: serde_json::from_value(json!({"id": started["id"]}))?,
    };
    assert!(observer.invoke(&wait).await.is_err());
    // Repeat the read to prove it does not duplicate the outcome.
    for _ in 0..2 {
        let ToolOutput::Data(outcome) = dispatcher.invoke(&wait).await? else {
            panic!("expected a process outcome")
        };
        assert_eq!(outcome["exit_code"], 7);
        let records = read_actions(root, "owner")?;
        let [parent, record] = records.as_slice() else {
            panic!("expected the turn and its command: {records:?}")
        };
        assert_eq!(parent.kind, ExternalActionKind::Turn);
        assert_eq!(record.parent_id, Some(parent.id));
        assert_eq!(record.kind, ExternalActionKind::Shell);
        assert_eq!(record.execution, ExternalActionExecution::Background);
        assert_eq!(
            record.status,
            ExternalActionStatus::Exited {
                exit_code: Some(7),
                success: false
            }
        );
        assert_eq!(record.command_id, Some(9));
    }
    turn.finish(ExternalActionStatus::Completed)?;
    Ok(())
}

#[tokio::test]
async fn failure_to_record_intent_prevents_launch() -> Result<(), Box<dyn Error>> {
    let directory = tempfile::tempdir()?;
    let root = directory.path();
    let journal = Journal::open(root.join("sessions.db"), "owner", WorkspaceRoot::new(root)?)?;
    let mut scope = journal.action_scope(&session(), None, None);
    scope.database = root.join("missing.db");
    let workspace = Workspace::new(root)?;
    let mut dispatcher = Dispatcher::new(&workspace, policy());
    dispatcher.attach_permissions(PermissionRequests::default());
    dispatcher.set_external_actions(Some(scope));
    let Err(error) = dispatcher
        .invoke(&ToolCall {
            id: "start".into(),
            name: "shell".into(),
            arguments: serde_json::from_value(json!({"script": "echo effect >>effect.txt"}))?,
        })
        .await
    else {
        panic!("launch must fail if the journal is unavailable");
    };
    assert!(matches!(
        error.downcast_ref(),
        Some(ExternalActionError::IntentStorage(_))
    ));
    assert!(!root.join("effect.txt").exists());
    assert!(!root.join("missing.db").exists());
    Ok(())
}

#[tokio::test]
async fn command_exit_survives_a_diagnostic_storage_failure() -> Result<(), Box<dyn Error>> {
    let directory = tempfile::tempdir()?;
    let root = directory.path();
    let path = root.join("sessions.db");
    let journal = Journal::open(path.clone(), "owner", WorkspaceRoot::new(root)?)?;
    let mut scope = journal.operation_scope();
    scope.set_goal(GoalId(1), GoalRevision(1));
    let workspace = Workspace::new(root)?;
    let mut dispatcher = Dispatcher::new(&workspace, policy());
    dispatcher.attach_permissions(PermissionRequests::default());
    dispatcher.set_external_actions(Some(scope.clone()));

    // Force a diagnostic write failure unless the command's outcome is already
    // durable; then force a full-disk failure even for correctly ordered writes.
    let connection = rusqlite::Connection::open(&path)?;
    connection.execute_batch(
        "CREATE TABLE action_diagnostics (
            attempt INTEGER NOT NULL, stream TEXT NOT NULL, expires INTEGER NOT NULL,
            complete INTEGER NOT NULL, bytes INTEGER NOT NULL, PRIMARY KEY (attempt, stream)
        ) STRICT;
        CREATE TRIGGER reject_diagnostic BEFORE INSERT ON action_diagnostics
        BEGIN
            SELECT CASE WHEN (SELECT outcome IS NULL FROM external_actions WHERE id = NEW.attempt)
                THEN RAISE(ABORT, 'outcome missing before diagnostics')
                ELSE RAISE(ABORT, 'simulated disk exhaustion') END;
        END;",
    )?;
    let ToolOutput::Data(outcome) = dispatcher
        .invoke(&ToolCall {
            id: "check".into(),
            name: "shell".into(),
            arguments: serde_json::from_value(json!({"script": "echo run >>effect.txt; exit 7"}))?,
        })
        .await?
    else {
        panic!("expected an observed process result")
    };
    assert_eq!(outcome["exit_code"], 7);
    assert!(
        outcome["diagnostics"]["stdout"]["error"]
            .as_str()
            .unwrap()
            .contains("simulated disk exhaustion")
    );
    assert_eq!(
        scope.actions()?[0].status,
        ExternalActionStatus::Exited {
            exit_code: Some(7),
            success: false
        }
    );
    assert!(scope.unresolved_for_goal(GoalId(1))?.is_empty());
    assert_eq!(fs::read_to_string(root.join("effect.txt"))?.trim(), "run");
    Ok(())
}

#[tokio::test]
async fn retained_diagnostics_reopen_without_relaunch() -> Result<(), Box<dyn Error>> {
    let directory = tempfile::tempdir()?;
    let root = directory.path();
    let path = root.join("sessions.db");
    let journal = Journal::open(path.clone(), "owner", WorkspaceRoot::new(root)?)?;
    let workspace = Workspace::new(root)?;
    let mut dispatcher = Dispatcher::new(&workspace, policy());
    dispatcher.attach_permissions(PermissionRequests::default());
    let scope = journal.operation_scope();
    dispatcher.set_external_actions(Some(scope.clone()));
    let script = if cfg!(windows) {
        "Add-Content effect.txt 'run'; [Console]::Write('A' * 70000); [Console]::Write('MIDDLE ERROR'); [Console]::Write('Z' * 70000); [Console]::Error.Write('stderr diagnostic'); exit 7"
    } else {
        "printf 'run\\n' >>effect.txt; printf '%070000d' 1; printf 'MIDDLE ERROR'; printf '%070000d' 2; printf 'stderr diagnostic' >&2; exit 7"
    };
    let ToolOutput::Data(outcome) = dispatcher
        .invoke(&ToolCall {
            id: "start".into(),
            name: "shell".into(),
            arguments: serde_json::from_value(json!({"script":script}))?,
        })
        .await?
    else {
        panic!("expected an outcome")
    };
    assert_eq!(outcome["exit_code"], 7);
    assert_eq!(outcome["stdout"]["truncated"], true);
    assert!(
        !outcome["stdout"]["text"]
            .as_str()
            .unwrap()
            .contains("MIDDLE ERROR")
    );
    let attempt_id = outcome["diagnostics"]["attempt_id"].as_i64().unwrap();

    let text = format!("{}💡{}", "Ж".repeat(32_767), "worker suffix".repeat(6000));
    let mut worker = scope.begin_agent("reader", None)?;
    let worker_id = worker.id();
    let preview = crate::process::retain_worker_reply(&mut worker, &text);
    assert_eq!(
        preview.chars().count(),
        crate::process::WORKER_PREVIEW_CHARS
    );
    worker.finish_result(ExternalActionStatus::Completed, Some(preview))?;
    drop(dispatcher);
    drop(journal);

    let reopened = Journal::open(path.clone(), "owner", WorkspaceRoot::new(root)?)?;
    let mut observer = Dispatcher::new(&workspace, crate::tools::read_only_policy());
    observer.set_external_actions(Some(reopened.operation_scope()));
    let query = |id, stream, cursor| ToolCall {
        id: "read".into(),
        name: "diagnostic_output".into(),
        arguments: json!({"attempt_id": id, "stream":stream, "cursor":cursor})
            .as_object()
            .unwrap()
            .clone(),
    };
    let ToolOutput::Data(first) = observer.invoke(&query(attempt_id, "stdout", 0)).await? else {
        panic!("expected first page")
    };
    let ToolOutput::Data(second) = observer
        .invoke(&query(
            attempt_id,
            "stdout",
            first["next_cursor"].as_u64().unwrap(),
        ))
        .await?
    else {
        panic!("expected next page")
    };
    assert!(second["text"].as_str().unwrap().contains("MIDDLE ERROR"));
    let ToolOutput::Data(stderr) = observer.invoke(&query(attempt_id, "stderr", 0)).await? else {
        panic!("expected stderr")
    };
    assert_eq!(stderr["text"], "stderr diagnostic");

    let mut reconstructed = String::new();
    let mut cursor = 0;
    loop {
        let mut call = query(worker_id, "reply", cursor);
        call.name = "agent_reply".into();
        call.arguments.remove("stream");
        let ToolOutput::Data(page) = observer.invoke(&call).await? else {
            panic!("expected worker page")
        };
        reconstructed.push_str(page["text"].as_str().unwrap());
        match page["next_cursor"].as_u64() {
            Some(next) => {
                assert!(next > cursor);
                cursor = next;
            }
            None => break,
        }
    }
    assert_eq!(reconstructed, text);
    let foreign = Journal::open(path, "other", WorkspaceRoot::new(root)?)?;
    observer.set_external_actions(Some(foreign.operation_scope()));
    assert!(
        observer
            .invoke(&query(attempt_id, "stdout", 0))
            .await
            .is_err()
    );
    assert!(
        observer
            .invoke(&query(worker_id, "reply", 0))
            .await
            .is_err()
    );
    assert_eq!(
        std::fs::read_to_string(root.join("effect.txt"))?
            .lines()
            .count(),
        1
    );
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn search_live_command_log_and_read_through_completion() -> Result<(), Box<dyn Error>> {
    let directory = tempfile::tempdir()?;
    let root = directory.path();
    let path = root.join("sessions.db");
    let journal = Journal::open(path.clone(), "owner", WorkspaceRoot::new(root)?)?;
    let workspace = Workspace::new(root)?;
    let mut dispatcher = Dispatcher::new(&workspace, policy());
    dispatcher.attach_permissions(PermissionRequests::default());
    dispatcher.set_external_actions(Some(journal.operation_scope()));
    let call = |name: &str, arguments: serde_json::Value| ToolCall {
        id: name.into(),
        name: name.into(),
        arguments: serde_json::from_value(arguments).unwrap(),
    };
    let ToolOutput::Data(start) = dispatcher.invoke(&call("shell", json!({
        "background": true,
        "script": "printf 'once\\n' >>effect.txt; printf '%070000d\\n' 1; printf 'MIDDLE ERROR\\n'; printf '%070000d\\n' 2; while [ ! -f release ]; do sleep 0.02; done; printf 'finished\\n'; exit 7"
    }))).await? else { panic!("expected background process") };
    let id = start["id"].as_u64().unwrap();
    let (attempt, cursor) = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            let ToolOutput::Data(live) = dispatcher
                .invoke(&call("process_output", json!({"id": id})))
                .await?
            else {
                panic!("expected live status")
            };
            if let Some(attempt) = live["diagnostics"]["attempt_id"].as_u64() {
                let ToolOutput::Data(page) = dispatcher
                    .invoke(&call(
                        "process_log",
                        json!({"attempt_id":attempt,"stream":"stdout","mode":"tail","lines":1}),
                    ))
                    .await?
                else {
                    panic!("expected tail")
                };
                if page["total_bytes"] == 140015 {
                    assert_eq!(page["live"], true);
                    return Ok::<_, Box<dyn Error>>((
                        attempt,
                        page["total_bytes"].as_u64().unwrap(),
                    ));
                }
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await??;
    let search = call(
        "process_log",
        json!({"attempt_id":attempt,"stream":"stdout","mode":"search","query":"MIDDLE ERROR"}),
    );
    let ToolOutput::Data(found) = dispatcher.invoke(&search).await? else {
        panic!("expected matches")
    };
    assert!(
        found["matches"].to_string().contains("MIDDLE ERROR"),
        "{found}"
    );
    fs::write(root.join("release"), b"")?;
    let ToolOutput::Data(finished) = dispatcher
        .invoke(&call("process_wait", json!({"id":id})))
        .await?
    else {
        panic!("expected finished process")
    };
    assert_eq!(finished["exit_code"], 7);
    assert_eq!(finished["diagnostics"]["attempt_id"], attempt);
    let read = call(
        "process_log",
        json!({"attempt_id":attempt,"stream":"stdout","cursor":cursor}),
    );
    let ToolOutput::Data(page) = dispatcher.invoke(&read).await? else {
        panic!("expected continuation")
    };
    assert_eq!(page["text"], "finished\n");
    assert_eq!(page["complete"], true);
    drop(dispatcher);
    drop(journal);
    let reopened = Journal::open(path, "owner", WorkspaceRoot::new(root)?)?;
    let mut observer = Dispatcher::new(&workspace, crate::tools::read_only_policy());
    observer.set_external_actions(Some(reopened.operation_scope()));
    let ToolOutput::Data(found) = observer.invoke(&search).await? else {
        panic!("expected archived matches")
    };
    assert!(
        found["matches"].to_string().contains("MIDDLE ERROR"),
        "{found}"
    );
    assert_eq!(fs::read_to_string(root.join("effect.txt"))?, "once\n");
    Ok(())
}
