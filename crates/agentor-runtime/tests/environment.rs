//! Opening the environment a client works in.

use agentor_runtime::application::{EnvironmentError, EnvironmentRoot, environment_at};

type TestResult = Result<(), Box<dyn std::error::Error>>;

#[test]
fn the_first_launch_creates_the_environment_and_the_next_one_opens_it() -> TestResult {
    let directory = tempfile::tempdir()?;
    let root = EnvironmentRoot::at(directory.path().join("environment"));
    environment_at(root.clone())?;
    environment_at(root)?;
    Ok(())
}

#[test]
fn an_environment_of_another_schema_version_is_named_as_such() -> TestResult {
    let directory = tempfile::tempdir()?;
    let root = EnvironmentRoot::at(directory.path().join("environment"));
    environment_at(root.clone())?;
    rusqlite::Connection::open(root.as_path().join("environment.sqlite3"))?.pragma_update(
        None,
        "user_version",
        1,
    )?;
    assert!(matches!(
        environment_at(root),
        Err(EnvironmentError::UnsupportedSchemaVersion { found: 1 })
    ));
    Ok(())
}
