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
