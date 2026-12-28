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
#[cfg(any(
    windows,
    target_os = "macos",
    all(target_os = "linux", target_env = "gnu")
))]
#[allow(dead_code, reason = "only pseudo-terminal tests use this helper")]
fn diagnostics() -> PathBuf {
    environment().with_extension("diagnostics")
}

/// A command running the binary under test in the test environment.
pub fn agentor() -> Command {
    agentor_in(environment())
}

/// A command whose environment is shared only by invocations for this fixture.
/// Distinct working roots do not isolate SQLite writer locks in the process-wide store.
#[allow(
    dead_code,
    reason = "only some integration fixtures need a private store"
)]
pub fn agentor_in(environment: &Path) -> Command {
    let mut command = Command::new(PROGRAM);
    command
        .env(ENVIRONMENT, environment)
        .env(DIAGNOSTICS, environment.with_extension("diagnostics"));
    command
}

/// Launch the native PTY with the same isolated state as ordinary test commands.
#[cfg(any(
    windows,
    target_os = "macos",
    all(target_os = "linux", target_env = "gnu")
))]
#[allow(dead_code, reason = "only pseudo-terminal tests launch this way")]
pub async fn terminal(
    root: &Path,
    arguments: &[String],
) -> Result<agentor_process::Terminal, agentor_process::TerminalError> {
    let mut env: Vec<_> = std::env::vars_os()
        .filter_map(|(key, value)| Some((key.into_string().ok()?, value.into_string().ok()?)))
        .collect();
    env.extend([
        (ENVIRONMENT.into(), environment().display().to_string()),
        (DIAGNOSTICS.into(), diagnostics().display().to_string()),
        ("NO_PROXY".into(), "127.0.0.1".into()),
    ]);
    agentor_process::Terminal::spawn_with_env(Path::new(PROGRAM), arguments, root, &env).await
}
