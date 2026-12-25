use std::{error::Error, fs};

use agentor_storage::{
    WorkspaceTrustDecision::{Trusted, Untrusted},
    WorkspaceTrustError, WorkspaceTrustStore as Store,
};
use agentor_workspace::WorkspaceRoot;
use rusqlite::Connection;

#[test]
fn lookup_does_not_create_a_database() -> Result<(), Box<dyn Error>> {
    let directory = tempfile::tempdir()?;
    let root = WorkspaceRoot::new(directory.path())?;
    let path = directory.path().join("trust.sqlite3");

    assert_eq!(Store::lookup(&path, &root)?, None);
    assert!(!path.exists());
    assert!(matches!(
        Store::lookup(directory.path(), &root),
        Err(WorkspaceTrustError::Sqlite(_))
    ));
    for special_path in ["", ":memory:", "file:trust.sqlite3?mode=memory"] {
        assert!(matches!(
            Store::lookup(special_path, &root),
            Err(WorkspaceTrustError::InvalidPath)
        ));
    }
    Ok(())
}

#[test]
fn records_and_replaces_decisions_for_the_exact_canonical_root() -> Result<(), Box<dyn Error>> {
    let directory = tempfile::tempdir()?;
    let root = WorkspaceRoot::new(directory.path())?;
    let same_root = WorkspaceRoot::new(directory.path().join("."))?;
    let child = directory.path().join("дочерний");
    fs::create_dir(&child)?;
    let child = WorkspaceRoot::new(child)?;
    let sibling = tempfile::tempdir()?;
    let sibling = WorkspaceRoot::new(sibling.path())?;
    let path = directory.path().join("trust.sqlite3");

    Store::record(&path, &root, Trusted)?;
    assert_eq!(Store::lookup(&path, &same_root)?, Some(Trusted));
    assert_eq!(Store::lookup(&path, &child)?, None);
    assert_eq!(Store::lookup(&path, &sibling)?, None);

    Store::record(&path, &child, Trusted)?;
    Store::record(&path, &same_root, Untrusted)?;
    Store::record(&path, &same_root, Untrusted)?;
    assert_eq!(Store::lookup(&path, &root)?, Some(Untrusted));
    assert_eq!(Store::lookup(&path, &child)?, Some(Trusted));
    Store::record(&path, &root, Trusted)?;
    assert_eq!(Store::lookup(&path, &root)?, Some(Trusted));
    Ok(())
}

#[cfg(target_os = "linux")]
#[test]
fn distinguishes_roots_that_have_the_same_lossy_unicode_representation()
-> Result<(), Box<dyn Error>> {
    use std::{ffi::OsStr, os::unix::ffi::OsStrExt};

    let directory = tempfile::tempdir()?;
    let first = directory.path().join(OsStr::from_bytes(b"root-\x80"));
    let second = directory.path().join(OsStr::from_bytes(b"root-\x81"));
    fs::create_dir(&first)?;
    fs::create_dir(&second)?;
    let first = WorkspaceRoot::new(first)?;
    let second = WorkspaceRoot::new(second)?;
    assert_eq!(
        first.as_path().to_string_lossy(),
        second.as_path().to_string_lossy()
    );

    let path = directory.path().join("trust.sqlite3");
    Store::record(&path, &first, Trusted)?;
    assert_eq!(Store::lookup(&path, &second)?, None);
    Store::record(&path, &second, Untrusted)?;
    assert_eq!(Store::lookup(&path, &first)?, Some(Trusted));
    assert_eq!(Store::lookup(&path, &second)?, Some(Untrusted));
    Ok(())
}

#[test]
fn rejects_foreign_and_unsupported_databases_without_modifying_them() -> Result<(), Box<dyn Error>>
{
    let directory = tempfile::tempdir()?;
    let root = WorkspaceRoot::new(directory.path())?;
    let path = directory.path().join("history.sqlite3");
    drop(agentor_storage::FileHistoryStore::open(&path)?);
    let before = fs::read(&path)?;
    assert!(matches!(
        Store::lookup(&path, &root),
        Err(WorkspaceTrustError::NotWorkspaceTrustDatabase)
    ));
    assert!(matches!(
        Store::record(&path, &root, Trusted),
        Err(WorkspaceTrustError::NotWorkspaceTrustDatabase)
    ));
    assert_eq!(fs::read(&path)?, before);

    let path = directory.path().join("trust.sqlite3");
    Store::record(&path, &root, Trusted)?;
    let connection = Connection::open(&path)?;
    connection.pragma_update(None, "user_version", 42)?;
    drop(connection);
    let before = fs::read(&path)?;
    assert!(matches!(
        Store::lookup(&path, &root),
        Err(WorkspaceTrustError::UnsupportedSchemaVersion { found: 42 })
    ));
    assert!(matches!(
        Store::record(&path, &root, Untrusted),
        Err(WorkspaceTrustError::UnsupportedSchemaVersion { found: 42 })
    ));
    assert_eq!(fs::read(&path)?, before);
    Ok(())
}

#[test]
fn lookup_does_not_initialize_an_empty_sqlite_file() -> Result<(), Box<dyn Error>> {
    let directory = tempfile::tempdir()?;
    let root = WorkspaceRoot::new(directory.path())?;
    let path = directory.path().join("trust.sqlite3");
    drop(Connection::open(&path)?);
    let before = fs::read(&path)?;
    assert!(matches!(
        Store::lookup(&path, &root),
        Err(WorkspaceTrustError::NotWorkspaceTrustDatabase)
    ));
    assert_eq!(fs::read(&path)?, before);
    Store::record(&path, &root, Untrusted)?;
    assert_eq!(Store::lookup(&path, &root)?, Some(Untrusted));
    Ok(())
}

#[test]
fn failed_update_rolls_back_the_decision_and_invalid_values_are_rejected()
-> Result<(), Box<dyn Error>> {
    let directory = tempfile::tempdir()?;
    let root = WorkspaceRoot::new(directory.path())?;
    let path = directory.path().join("trust.sqlite3");
    Store::record(&path, &root, Trusted)?;
    let connection = Connection::open(&path)?;
    connection.execute_batch(
        "CREATE TRIGGER fail_after_update AFTER UPDATE ON workspace_trust
         BEGIN SELECT RAISE(FAIL, 'test write failure'); END;",
    )?;
    assert!(matches!(
        Store::record(&path, &root, Untrusted),
        Err(WorkspaceTrustError::Sqlite(_))
    ));
    assert_eq!(Store::lookup(&path, &root)?, Some(Trusted));

    connection.execute_batch(
        "DROP TRIGGER fail_after_update;
         PRAGMA ignore_check_constraints = ON;
         UPDATE workspace_trust SET decision = 2;",
    )?;
    assert!(matches!(
        Store::lookup(&path, &root),
        Err(WorkspaceTrustError::InvalidDecision { found: 2 })
    ));
    Ok(())
}
