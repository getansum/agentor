use std::{error::Error, path::Path};

use agentor_protocol::CommandExecution;
use agentor_runtime::session_store::{ExternalActionKind, ExternalActionStatus, ExternalActions};
use agentor_storage::{EnvironmentRoot, SessionId};
use serde_json::Value;
#[path = "support/binary.rs"]
mod binary;

fn saved_actions(directory: &Path, id: &SessionId) -> Result<Value, Box<dyn Error>> {
    let output = binary::agentor()
        .current_dir(directory)
        .args(["session", "actions", "--session", id.as_str()])
        .output()?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(serde_json::from_slice(&output.stdout)?)
}

#[test]
fn reads_external_action_outcomes_of_a_session_without_turns() -> Result<(), Box<dyn Error>> {
    let directory = tempfile::tempdir()?;
    let project = directory.path();
    let environment = EnvironmentRoot::at(binary::environment());
    let session = SessionId::new("owner")?;
    let scope = ExternalActions::for_session(
        agentor_runtime::application::session_tape(environment, &session, project)?,
        &agentor_core::Session::new(String::new(), String::new(), Vec::new()),
        None,
        Some(agentor_protocol::CommandId(41)),
    );
    let begin = || {
        scope.begin(
            ExternalActionKind::Shell,
            CommandExecution::Foreground,
            None,
        )
    };
    let interrupted = begin()?;
    let completed = begin()?;
    drop(interrupted);
    completed.finish(ExternalActionStatus::Exited {
        exit_code: Some(0),
        success: true,
    })?;

    let actions = saved_actions(project, &session)?;
    assert_eq!(actions.as_array().map(Vec::len), Some(2));
    let records = &actions;
    assert_eq!(records[0]["status"], "outcome_unknown");
    assert_eq!(records[0]["kind"], "shell");
    assert_eq!(records[0]["command_id"], 41);
    assert_eq!(records[1]["status"], "exited");
    assert_eq!(records[1]["exit_code"], 0);
    assert_eq!(saved_actions(project, &session)?, actions);

    // The same session name in another working root is another session.
    let other = tempfile::tempdir()?;
    assert_eq!(
        saved_actions(other.path(), &session)?,
        serde_json::json!([])
    );
    Ok(())
}
