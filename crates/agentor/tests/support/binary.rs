//! The `agentor` binary under test, bound to an environment of its own.
//!
//! Saved sessions live in the user's Agentor Environment. A test must neither
//! read nor write the developer's real one, so every command built here names
//! an environment private to the test process. Sessions of different tests do
//! not meet in it: each test works in its own working root, and a session is
//! identified by the root together with its name.
use std::{
    path::{Path, PathBuf},
    process::Command,
    sync::LazyLock,
};

const PROGRAM: &str = env!("CARGO_BIN_EXE_agentor");
const ENVIRONMENT: &str = "AGENTOR_ENVIRONMENT";
const DIAGNOSTICS: &str = "AGENTOR_DIAGNOSTICS";

/// The environment of this test process. The directory is created on first
/// use and left to the operating system's temporary-file cleanup: a static is
/// not dropped when the test process exits.
#[allow(
    dead_code,
    reason = "only tests that seed or read the saved state need the path"
)]
pub fn environment() -> &'static Path {
    static ENVIRONMENT_DIRECTORY: LazyLock<PathBuf> = LazyLock::new(|| {
        tempfile::Builder::new()
            .prefix("agentor-test-environment-")
            .tempdir()
            .unwrap_or_else(|error| panic!("create the test environment directory: {error}"))
            .keep()
    });
    &ENVIRONMENT_DIRECTORY
}

/// Diagnostics are always recorded, so they too belong to the test process.
fn diagnostics() -> PathBuf {
    environment().with_extension("diagnostics")
}

/// A command running the binary under test in the test environment.
pub fn agentor() -> Command {
    let mut command = Command::new(PROGRAM);
    command
        .env(ENVIRONMENT, environment())
        .env(DIAGNOSTICS, diagnostics());
    command
}

/// The program and leading arguments that run the binary under test in the
/// test environment where the launcher accepts no variables of its own, such
/// as a pseudo-terminal: `env` sets the variable and executes the binary.
#[cfg(unix)]
#[allow(dead_code, reason = "only pseudo-terminal tests launch this way")]
pub fn terminal(arguments: impl IntoIterator<Item = String>) -> (&'static Path, Vec<String>) {
    let mut command = vec![
        format!("{ENVIRONMENT}={}", environment().display()),
        format!("{DIAGNOSTICS}={}", diagnostics().display()),
        PROGRAM.to_owned(),
    ];
    command.extend(arguments);
    (Path::new("/usr/bin/env"), command)
}
