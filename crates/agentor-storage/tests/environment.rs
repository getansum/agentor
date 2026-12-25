//! Раскладка среды и правила явной инициализации из `docs/environment-storage.md`:
//! чистый старт без подмены отсутствующей базы и без перезаписи существующей.

use std::{fs, path::Path};

use agentor_storage::{
    ConversationFilter, ConversationId, EnvironmentError, EnvironmentRoot, FileHistoryStore,
    ProjectId,
};
use rusqlite::Connection;

fn database(root: &EnvironmentRoot) -> std::path::PathBuf {
    root.as_path().join("environment.sqlite3")
}

#[test]
fn initialize_creates_layout_and_opens_empty_environment() -> Result<(), Box<dyn std::error::Error>>
{
    let directory = tempfile::tempdir()?;
    let root = EnvironmentRoot::at(directory.path().join("environment"));
    let store = root.initialize()?;

    assert!(database(&root).is_file());
    assert!(root.as_path().join("objects").is_dir());
    assert!(root.as_path().join("locks").is_dir());
    assert!(root.as_path().join("tmp").is_dir());
    assert!(store.projects()?.is_empty());
    assert!(store.conversations(ConversationFilter::All)?.is_empty());
    drop(store);

    let reopened = root.open()?;
    assert_eq!(
        reopened.root().map(EnvironmentRoot::as_path),
        Some(root.as_path())
    );
    assert_eq!(reopened.projects()?.len(), 0);
    Ok(())
}

/// The user's data directory has no `agentor` directory before the first
/// launch: initialization creates the path down to the environment.
#[test]
fn initialize_creates_missing_parent_directories() -> Result<(), Box<dyn std::error::Error>> {
    let directory = tempfile::tempdir()?;
    let root = EnvironmentRoot::at(directory.path().join("data/agentor/environment"));
    drop(root.initialize()?);

    assert!(database(&root).is_file());
    root.open()?;
    Ok(())
}

#[test]
fn repeated_initialization_is_rejected_without_rewriting() -> Result<(), Box<dyn std::error::Error>>
{
    let directory = tempfile::tempdir()?;
    let root = EnvironmentRoot::at(directory.path().join("environment"));
    let mut store = root.initialize()?;
    store.create_project(ProjectId::new("store")?, "Store", 1)?;

    assert!(matches!(
        root.initialize(),
        Err(EnvironmentError::AlreadyInitialized { .. })
    ));

    let reopened = root.open()?;
    let projects = reopened.projects()?;
    assert_eq!(projects.len(), 1);
    assert_eq!(projects[0].name, "Store");
    Ok(())
}

#[test]
fn opening_missing_environment_fails_without_creating_it() -> Result<(), Box<dyn std::error::Error>>
{
    let directory = tempfile::tempdir()?;
    let root = EnvironmentRoot::at(directory.path().join("absent"));

    assert!(matches!(
        root.open(),
        Err(EnvironmentError::MissingDatabase { .. })
    ));
    assert!(!root.as_path().exists());
    Ok(())
}

#[test]
fn foreign_database_is_rejected_unchanged() -> Result<(), Box<dyn std::error::Error>> {
    let directory = tempfile::tempdir()?;
    let root = EnvironmentRoot::at(directory.path().join("environment"));
    drop(root.initialize()?);
    fs::remove_file(database(&root))?;
    drop(FileHistoryStore::open(database(&root))?);

    assert!(matches!(
        root.open(),
        Err(EnvironmentError::ForeignDatabase)
    ));
    Ok(())
}

#[test]
fn unknown_schema_version_is_rejected() -> Result<(), Box<dyn std::error::Error>> {
    let directory = tempfile::tempdir()?;
    let root = EnvironmentRoot::at(directory.path().join("environment"));
    drop(root.initialize()?);
    Connection::open(database(&root))?.pragma_update(None, "user_version", 42)?;

    assert!(matches!(
        root.open(),
        Err(EnvironmentError::UnsupportedSchemaVersion { found: 42 })
    ));
    Ok(())
}

/// The first layout had no session catalog. There are no migrations: it is
/// refused on open and left as it was.
#[test]
fn the_layout_before_the_session_catalog_is_rejected() -> Result<(), Box<dyn std::error::Error>> {
    let directory = tempfile::tempdir()?;
    let root = EnvironmentRoot::at(directory.path().join("environment"));
    drop(root.initialize()?);
    Connection::open(database(&root))?.pragma_update(None, "user_version", 1)?;

    assert!(matches!(
        root.open(),
        Err(EnvironmentError::UnsupportedSchemaVersion { found: 1 })
    ));
    let version: i32 =
        Connection::open(database(&root))?
            .pragma_query_value(None, "user_version", |row| row.get(0))?;
    assert_eq!(version, 1);
    Ok(())
}

#[test]
fn incomplete_layout_is_rejected() -> Result<(), Box<dyn std::error::Error>> {
    let directory = tempfile::tempdir()?;
    let root = EnvironmentRoot::at(directory.path().join("environment"));
    drop(root.initialize()?);
    fs::remove_dir_all(root.as_path().join("locks"))?;

    assert!(matches!(
        root.open(),
        Err(EnvironmentError::IncompleteLayout { .. })
    ));
    Ok(())
}

#[cfg(unix)]
#[test]
fn replaced_database_symlink_is_rejected() -> Result<(), Box<dyn std::error::Error>> {
    let directory = tempfile::tempdir()?;
    let root = EnvironmentRoot::at(directory.path().join("environment"));
    drop(root.initialize()?);
    fs::remove_file(database(&root))?;
    std::os::unix::fs::symlink(directory.path().join("elsewhere.sqlite3"), database(&root))?;

    assert!(matches!(
        root.open(),
        Err(EnvironmentError::IncompleteLayout { .. })
    ));
    Ok(())
}

#[test]
fn user_default_points_to_the_private_user_directory() {
    match EnvironmentRoot::user_default() {
        Ok(root) => {
            assert!(root.as_path().is_absolute());
            // The process running the tests may itself be pointed at another
            // environment; the override then wins over the user directory.
            match std::env::var_os(agentor_storage::ENVIRONMENT_OVERRIDE) {
                Some(path) if Path::new(&path).is_absolute() => {
                    assert_eq!(root.as_path(), Path::new(&path));
                }
                _ => assert_eq!(
                    root.as_path().file_name(),
                    Some(std::ffi::OsStr::new("environment"))
                ),
            }
        }
        Err(EnvironmentError::NoUserDirectory) => {}
        Err(error) => panic!("unexpected environment error: {error}"),
    }
}

#[test]
fn identifiers_restrict_the_lock_file_name_charset() {
    assert!(matches!(
        ConversationId::new("../escape"),
        Err(EnvironmentError::InvalidConversationId)
    ));
    assert!(matches!(
        ConversationId::new(""),
        Err(EnvironmentError::InvalidConversationId)
    ));
    assert!(matches!(
        ProjectId::new("space out"),
        Err(EnvironmentError::InvalidProjectId)
    ));
    assert!(ConversationId::new("conv-1_A").is_ok());
}
