//! CLI adapter for one read-only runtime turn.

mod output;

use std::{env, io, path::Path};

use agentor_runtime::{
    CancellationToken,
    headless::{self, FailureCode, Options, SavedSession},
};

pub(crate) use agentor_runtime::headless::{Command, Outcome};
pub(crate) use output::{Format, Output, exit_code, new_session_id};

/// Runs one turn, in the session `output` reports when it is `saved`.
pub(crate) async fn run(
    config_path: Option<&Path>,
    profile: Option<&str>,
    (command, saved): (Command, bool),
    output: &mut Output<impl io::Write + Send>,
    cancellation: &CancellationToken,
) -> io::Result<Outcome> {
    let directory = match env::current_dir() {
        Ok(path) => path,
        Err(error) => return Ok(Outcome::failed(FailureCode::Setup, error)),
    };
    let home = crate::user_home();
    let session = if saved {
        match agentor_runtime::application::user_environment() {
            Ok(environment) => Some(SavedSession {
                environment,
                id: output.session_id().clone(),
            }),
            Err(error) => return Ok(Outcome::failed(FailureCode::Session, error)),
        }
    } else {
        None
    };
    headless::run(
        Options {
            directory: &directory,
            home: home.as_deref(),
            config_path,
            profile,
            session,
        },
        command,
        cancellation,
        |event| output.event(event),
    )
    .await
}
