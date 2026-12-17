use std::{error::Error, path::Path, process::Command};

use agentor_storage::{SessionId, SessionStore};
use agentor_workspace::WorkspaceRoot;
use serde_json::Value;

fn saved_actions(
    directory: &Path,
    database: &Path,
    id: &SessionId,
) -> Result<Value, Box<dyn Error>> {
    let output = Command::new(env!("CARGO_BIN_EXE_agentor"))
        .current_dir(directory)
        .args(["session", "actions", "--session-db"])
        .arg(database)
        .args(["--session", id.as_str()])
        .output()?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(serde_json::from_slice(&output.stdout)?)
}

#[test]
fn reads_external_action_outcomes_without_a_conversation_snapshot() -> Result<(), Box<dyn Error>> {
    let directory = tempfile::tempdir()?;
    let database = directory.path().join("sessions.db");
    let root = WorkspaceRoot::new(directory.path())?;
    let session = SessionId::new("owner")?;
    let store = SessionStore::open(&database)?;
    let workspace = root.as_path().as_os_str().as_encoded_bytes();
    let intent = br#"{"kind":"shell","execution":"foreground","command_id":41}"#;
    let interrupted = SessionStore::begin_external_action(&database, &session, workspace, intent)?;
    let completed = SessionStore::begin_external_action(&database, &session, workspace, intent)?;
    drop(interrupted);
    completed.finish(br#"{"status":"exited","exit_code":0,"success":true}"#)?;

    assert!(store.load(&session)?.is_none());
    let actions = saved_actions(directory.path(), &database, &session)?;
    assert_eq!(actions.as_array().map(Vec::len), Some(2));
    let records = &actions;
    assert_eq!(records[0]["status"], "outcome_unknown");
    assert_eq!(records[0]["kind"], "shell");
    assert_eq!(records[0]["command_id"], 41);
    assert_eq!(records[1]["status"], "exited");
    assert_eq!(records[1]["exit_code"], 0);
    assert_eq!(
        saved_actions(directory.path(), &database, &session)?,
        actions
    );

    let other = tempfile::tempdir()?;
    assert_eq!(
        saved_actions(other.path(), &database, &session)?,
        serde_json::json!([])
    );
    Ok(())
}
