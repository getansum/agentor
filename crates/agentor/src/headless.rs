//! CLI adapter for one read-only runtime turn.

mod output;

use std::{env, io, path::Path};

use agentor_runtime::{
    CancellationToken,
    headless::{self, FailureCode, Options},
};

pub(crate) use agentor_runtime::headless::{Command, Outcome};
pub(crate) use output::{Format, Output, exit_code, new_session_id};

pub(crate) async fn run(
    config_path: Option<&Path>,
    profile: Option<&str>,
    command: Command,
    output: &mut Output<impl io::Write + Send>,
    cancellation: &CancellationToken,
) -> io::Result<Outcome> {
    let directory = match env::current_dir() {
        Ok(path) => path,
        Err(error) => return Ok(Outcome::failed(FailureCode::Setup, error)),
    };
    let home = crate::user_home();
    let session_id = output.session_id().clone();
    headless::run(
        Options {
            directory: &directory,
            home: home.as_deref(),
            config_path,
            profile,
            session_id: &session_id,
            environment: None,
        },
        command,
        cancellation,
        |event| output.event(event),
    )
    .await
}
