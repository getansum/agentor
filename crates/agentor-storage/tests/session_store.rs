use agentor_storage::{SessionId, SessionPayload, SessionStore, StorageError};
use rusqlite::Connection;

#[test]
fn catalog_stamp_detects_local_and_external_changes() -> Result<(), Box<dyn std::error::Error>> {
    let directory = tempfile::tempdir()?;
    let path = directory.path().join("sessions.db");
    let mut desktop = SessionStore::open(&path)?;
    let mut cli = SessionStore::open(&path)?;

    let empty = desktop.catalog_stamp()?;
    assert!(desktop.catalog("project")?.is_empty());
    assert_eq!(desktop.catalog_stamp()?, empty);

    let mut first = desktop.register_session("project", None)?;
    let created = desktop.catalog_stamp()?;
    assert_ne!(created, empty);
    first.title = "Renamed in Desktop".into();
    desktop.update_session("project", &mut first, false)?;
    let renamed = desktop.catalog_stamp()?;
    assert_ne!(renamed, created);
    assert_eq!(desktop.catalog("project")?[0].title, "Renamed in Desktop");

    let second = cli.create_session("project", "Created by CLI", None)?;
    let external = desktop.catalog_stamp()?;
    assert_ne!(external, renamed);
    assert_eq!(desktop.catalog("project")?.len(), 2);
    assert_eq!(desktop.catalog_stamp()?, external);

    cli.delete_session("project", second.number)?;
    assert_ne!(desktop.catalog_stamp()?, external);
    let remaining = desktop.catalog("project")?;
    assert_eq!(remaining.len(), 1);
    assert_eq!(remaining[0].number, first.number);
    Ok(())
}

#[test]
fn catalog_isolates_workspaces_and_forks() -> Result<(), Box<dyn std::error::Error>> {
    let directory = tempfile::tempdir()?;
    let path = directory.path().join("sessions.db");
    let mut store = SessionStore::open(&path)?;
    let original = store.register_session("/old", None)?;
    store.save(
        &original.id,
        &SessionPayload {
            version: 1,
            bytes: vec![0xca, 0xfe],
        },
    )?;
    let fresh = store.register_session("/other", None)?;
    assert_ne!(fresh.id.as_str(), "/other");
    assert!(
        store
            .create_session("/other", "bad", Some(&original.id))
            .is_err()
    );
    let mut branch = store.create_session("/old", "branch", Some(&original.id))?;
    let mut stale = branch.clone();
    store.update_session("/old", &mut branch, true)?;
    assert!(store.update_session("/old", &mut stale, true).is_err());
    assert!(store.delete_session("/other", original.number).is_err());
    assert!(store.delete_session("/old", branch.number).is_err());
    store.delete_session("/old", original.number)?;
    assert_eq!(store.load(&original.id)?, None);
    let mut reopened = SessionStore::open(path)?;
    assert_eq!(reopened.register_session("/old", None)?.id, branch.id);
    assert_eq!(reopened.load(&branch.id)?.unwrap().bytes, [0xca, 0xfe]);
    Ok(())
}

#[test]
fn snapshots_are_replaced_by_id_and_survive_reopening() -> Result<(), Box<dyn std::error::Error>> {
    let directory = tempfile::tempdir()?;
    let path = directory.path().join("sessions.sqlite3");
    let id = SessionId::new("сессия 'A'")?;
    let other_id = SessionId::new("сессия 'a'")?;
    let initial = SessionPayload {
        version: 1,
        bytes: b"initial".to_vec(),
    };
    let replacement = SessionPayload {
        version: u32::MAX,
        bytes: vec![0, 255, 3],
    };
    let other = SessionPayload {
        version: 0,
        bytes: Vec::new(),
    };

    {
        let mut store = SessionStore::open(&path)?;
        assert_eq!(store.load(&id)?, None);
        store.save(&id, &initial)?;
        store.save(&other_id, &other)?;
        assert_eq!(store.load(&id)?, Some(initial));
        store.save(&id, &replacement)?;
        store.save(&id, &replacement)?;
    }

    let store = SessionStore::open(&path)?;
    assert_eq!(store.load(&id)?.as_ref(), Some(&replacement));
    assert_eq!(SessionStore::load_existing(&path, &id)?, Some(replacement));
    assert_eq!(store.load(&other_id)?, Some(other));
    Ok(())
}

#[test]
fn failed_update_rolls_back_the_entire_snapshot() -> Result<(), Box<dyn std::error::Error>> {
    let directory = tempfile::tempdir()?;
    let path = directory.path().join("sessions.sqlite3");
    let id = SessionId::new("session")?;
    let initial = SessionPayload {
        version: 1,
        bytes: vec![1],
    };
    let replacement = SessionPayload {
        version: 2,
        bytes: vec![2],
    };

    {
        let mut store = SessionStore::open(&path)?;
        store.save(&id, &initial)?;
        let connection = Connection::open(&path)?;
        // RAISE(FAIL) does not undo changes already made by the statement.
        connection.execute_batch(
            "CREATE TRIGGER fail_after_update AFTER UPDATE ON sessions
             BEGIN SELECT RAISE(FAIL, 'test write failure'); END;",
        )?;
        assert!(matches!(
            store.save(&id, &replacement),
            Err(StorageError::Sqlite(_))
        ));
        assert_eq!(store.load(&id)?.as_ref(), Some(&initial));
        assert!(matches!(
            SessionStore::compare_and_swap_existing(&path, &id, &initial, &replacement),
            Err(StorageError::Sqlite(_))
        ));
        assert_eq!(store.load(&id)?.as_ref(), Some(&initial));
        assert!(matches!(
            store.compare_and_swap(&id, Some(&initial), &replacement),
            Err(StorageError::Sqlite(_))
        ));
        assert_eq!(store.load(&id)?.as_ref(), Some(&initial));
    }

    assert_eq!(SessionStore::open(&path)?.load(&id)?, Some(initial));
    Ok(())
}

#[test]
fn compare_and_swap_requires_the_exact_version_and_blob() -> Result<(), Box<dyn std::error::Error>>
{
    let directory = tempfile::tempdir()?;
    let path = directory.path().join("sessions.sqlite3");
    let id = SessionId::new("session")?;
    let initial = SessionPayload {
        version: 2,
        bytes: vec![0, 255],
    };
    let replacement = SessionPayload {
        version: 4,
        bytes: vec![0, 254],
    };
    let mut writer = SessionStore::open(&path)?;
    let store = SessionStore::open(&path)?;
    assert!(!store.compare_and_swap(&id, Some(&initial), &replacement)?);
    assert!(!SessionStore::compare_and_swap_existing(
        &path,
        &id,
        &initial,
        &replacement
    )?);
    writer.save(&id, &initial)?;
    let expected = SessionStore::load_existing(&path, &id)?.unwrap();
    for intervening in [
        SessionPayload {
            version: 3,
            bytes: initial.bytes.clone(),
        },
        SessionPayload {
            version: initial.version,
            bytes: vec![0, 253],
        },
    ] {
        writer.save(&id, &intervening)?;
        assert!(!store.compare_and_swap(&id, Some(&expected), &replacement)?);
        assert!(!SessionStore::compare_and_swap_existing(
            &path,
            &id,
            &expected,
            &replacement
        )?);
        assert_eq!(writer.load(&id)?, Some(intervening));
    }
    writer.save(&id, &initial)?;
    assert!(SessionStore::compare_and_swap_existing(
        &path,
        &id,
        &expected,
        &replacement
    )?);
    assert_eq!(writer.load(&id)?, Some(replacement));
    Ok(())
}

#[test]
fn refuses_an_unrelated_database() -> Result<(), Box<dyn std::error::Error>> {
    let directory = tempfile::tempdir()?;
    let path = directory.path().join("unrelated.sqlite3");
    let connection = Connection::open(&path)?;
    connection.execute_batch("CREATE TABLE example (id INTEGER PRIMARY KEY)")?;

    assert!(matches!(
        SessionStore::open(&path),
        Err(StorageError::NotSessionDatabase)
    ));
    assert!(matches!(
        SessionStore::load_existing(&path, &SessionId::new("session")?),
        Err(StorageError::NotSessionDatabase)
    ));
    let version: i32 = connection.pragma_query_value(None, "user_version", |row| row.get(0))?;
    let tables: i64 = connection.query_row(
        "SELECT COUNT(*) FROM sqlite_schema WHERE type = 'table'",
        [],
        |row| row.get(0),
    )?;
    assert_eq!(version, 0);
    assert_eq!(tables, 1);
    Ok(())
}

#[test]
fn refuses_an_unknown_schema_version() -> Result<(), Box<dyn std::error::Error>> {
    let directory = tempfile::tempdir()?;
    let path = directory.path().join("future.sqlite3");
    drop(SessionStore::open(&path)?);
    let connection = Connection::open(&path)?;
    connection.pragma_update(None, "user_version", 42)?;

    assert!(matches!(
        SessionStore::open(&path),
        Err(StorageError::UnsupportedSchemaVersion { found: 42 })
    ));
    assert!(matches!(
        SessionStore::load_existing(&path, &SessionId::new("session")?),
        Err(StorageError::UnsupportedSchemaVersion { found: 42 })
    ));
    let version: i32 = connection.pragma_query_value(None, "user_version", |row| row.get(0))?;
    assert_eq!(version, 42);
    Ok(())
}

#[test]
fn reading_an_existing_snapshot_does_not_initialize_storage()
-> Result<(), Box<dyn std::error::Error>> {
    let directory = tempfile::tempdir()?;
    let path = directory.path().join("sessions.sqlite3");
    let id = SessionId::new("session")?;
    assert!(matches!(
        SessionStore::load_existing(&path, &id),
        Err(StorageError::Sqlite(_))
    ));
    assert!(!path.exists());

    drop(Connection::open(&path)?);
    let before = std::fs::read(&path)?;
    assert!(matches!(
        SessionStore::load_existing(&path, &id),
        Err(StorageError::NotSessionDatabase)
    ));
    assert_eq!(std::fs::read(&path)?, before);
    assert_eq!(SessionStore::open(&path)?.load(&id)?, None);
    assert_eq!(SessionStore::load_existing(&path, &id)?, None);
    Ok(())
}

#[test]
fn visiting_existing_snapshots_checks_the_limit_before_visiting() -> Result<(), StorageError> {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("sessions.sqlite3");
    let mut store = SessionStore::open(&path)?;
    let mut expected = Vec::new();
    for (id, version) in [("z", 1), ("A", 2)] {
        let id = SessionId::new(id)?;
        let payload = SessionPayload {
            version,
            bytes: vec![0, 255],
        };
        store.save(&id, &payload)?;
        expected.push((id, payload));
    }

    assert!(matches!(
        SessionStore::visit_existing::<StorageError>(&path, 1, |_, _| unreachable!()),
        Err(StorageError::SessionScanLimitExceeded { limit: 1 })
    ));
    let mut actual = Vec::new();
    SessionStore::visit_existing::<StorageError>(&path, 2, |id, payload| {
        actual.push((id, payload.clone()));
        Ok(())
    })?;
    actual.sort_unstable_by(|(left, _), (right, _)| left.as_str().cmp(right.as_str()));
    expected.reverse();
    assert_eq!(actual, expected);
    Ok(())
}

#[test]
fn compare_and_swap_does_not_create_or_initialize_storage() -> Result<(), Box<dyn std::error::Error>>
{
    let directory = tempfile::tempdir()?;
    let path = directory.path().join("sessions.sqlite3");
    let id = SessionId::new("session")?;
    let payload = SessionPayload {
        version: 1,
        bytes: vec![1],
    };
    assert!(matches!(
        SessionStore::compare_and_swap_existing(&path, &id, &payload, &payload),
        Err(StorageError::Sqlite(_))
    ));
    assert!(!path.exists());
    drop(Connection::open(&path)?);
    let before = std::fs::read(&path)?;
    assert!(matches!(
        SessionStore::compare_and_swap_existing(&path, &id, &payload, &payload),
        Err(StorageError::NotSessionDatabase)
    ));
    assert_eq!(std::fs::read(&path)?, before);
    Ok(())
}

#[test]
fn rejects_empty_and_nul_ids_and_temporary_database_paths() {
    for id in ["", "session\0suffix"] {
        assert!(matches!(
            SessionId::new(id),
            Err(StorageError::InvalidSessionId)
        ));
    }
    let id = SessionId::new("session").unwrap();
    for path in ["", ":memory:", "file::memory:?cache=shared"] {
        assert!(matches!(
            SessionStore::open(path),
            Err(StorageError::InvalidPath)
        ));
        assert!(matches!(
            SessionStore::load_existing(path, &id),
            Err(StorageError::InvalidPath)
        ));
    }
}
