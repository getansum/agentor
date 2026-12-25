//! Fixtures for client tests using fake model providers, never needed by applications.
#![allow(
    clippy::expect_used,
    reason = "a fixture that cannot be built fails the test where it broke"
)]

use agentor_config::EditFormat;
use agentor_core::PermissionPolicy;
use agentor_model::{Message, ToolDefinition};

pub use crate::tools::{Editing, read_only_policy};
use crate::{
    session_store::{SessionTape, TapeEntry},
    tools_host::GoalToolHost,
};
use agentor_storage::{EnvironmentRoot, SessionId};
use std::path::Path;

/// The environment of the fixture project `directory`, kept inside it.
pub fn fixture_environment(directory: &Path) -> EnvironmentRoot {
    crate::application::environment_at(EnvironmentRoot::at(directory.join("environment")))
        .expect("the fixture environment opens")
}

/// The tape of the session `fixture` of the project `directory`, over a
/// connection of its own: a second call is a second client.
pub fn fixture_tape(directory: &Path) -> SessionTape {
    crate::application::session_tape(
        fixture_environment(directory),
        &SessionId::new("fixture").expect("a valid name"),
        directory,
    )
    .expect("the fixture tape opens")
}

/// Adds a dialogue to the tape of the session `fixture`, as another client
/// that had it would have left it.
pub fn save_dialogue(directory: &Path, messages: &[Message]) {
    let history = agentor_core::RestoredHistory {
        messages: messages.to_vec(),
    };
    let entries: Vec<_> = history
        .records()
        .iter()
        .map(|payload| TapeEntry::dialogue(payload).expect("the record is encoded"))
        .collect();
    fixture_tape(directory)
        .commit(&entries)
        .expect("the dialogue is saved");
}

/// Makes the fixture environment refuse new records of `kind`.
pub fn refuse_records(directory: &Path, kind: &str) {
    fixture_database(directory)
        .execute_batch(&format!(
            "CREATE TRIGGER refuse_{kind} BEFORE INSERT ON session_records WHEN NEW.kind = '{kind}'
             BEGIN SELECT RAISE(ABORT, 'refused by the fixture'); END;"
        ))
        .expect("the trigger is created");
}

/// Overwrites the payloads of saved records of `kind`, as a damaged store.
pub fn replace_payloads(directory: &Path, kind: &str, payload: &str) {
    fixture_database(directory)
        .execute(
            "UPDATE session_records SET payload = ?1 WHERE kind = ?2",
            [payload, kind],
        )
        .expect("the payload is replaced");
}

fn fixture_database(directory: &Path) -> rusqlite::Connection {
    fixture_environment(directory);
    rusqlite::Connection::open(directory.join("environment/environment.sqlite3"))
        .expect("the fixture database opens")
}

/// The read-only catalog a runtime session advertises, including the
/// host-owned `session_goal` tool that a bare `agentor-tools-host` catalog
/// cannot know about.
pub fn definitions() -> serde_json::Result<Vec<ToolDefinition>> {
    definitions_for(read_only_policy(), Editing::default().format)
}

/// The catalog a runtime session advertises for `policy` and `format`.
pub fn definitions_for(
    policy: PermissionPolicy,
    format: EditFormat,
) -> serde_json::Result<Vec<ToolDefinition>> {
    crate::tools::hosted_definitions(policy, format, &GoalToolHost)
}
