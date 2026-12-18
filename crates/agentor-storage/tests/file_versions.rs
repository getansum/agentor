use agentor_storage::{
    ChangeSetId, FileChange, FileHistoryError, FileHistoryStore, FileRevision, FileVersionError,
    FileVersionId, FileVersionStore, HistoryPath, HistoryWorkspaceId,
};
use rusqlite::{Connection, params};

#[test]
fn repeated_puts_share_a_row_and_distinct_bytes_survive_reopen()
-> Result<(), Box<dyn std::error::Error>> {
    let directory = tempfile::tempdir()?;
    let database = directory.path().join("versions.sqlite3");
    let binary = b"\0\xffbytes\n";
    let (empty_id, binary_id) = {
        let mut first = FileVersionStore::open(&database)?;
        let mut second = FileVersionStore::open(&database)?;
        let empty_id = first.put(b"")?;
        assert_eq!(
            empty_id.as_str(),
            "af1349b9f5f9a1a6a0404dea36dcc9499bcb25c9adc112b7cc9a93cae41f3262"
        );
        let binary_id = first.put(binary)?;
        assert_ne!(binary_id, empty_id);
        assert_eq!(second.put(binary)?, binary_id);
        (empty_id, binary_id)
    };

    let connection = Connection::open(&database)?;
    let count: i64 =
        connection.query_row("SELECT count(*) FROM file_versions", [], |row| row.get(0))?;
    assert_eq!(count, 2);

    let store = FileVersionStore::open(&database)?;
    assert_eq!(store.load(&empty_id)?, Some(Vec::new()));
    assert_eq!(store.load(&binary_id)?.as_deref(), Some(binary.as_slice()));
    let missing = FileVersionId::new(blake3::hash(b"missing").to_hex().as_str())?;
    assert_eq!(store.load(&missing)?, None);
    Ok(())
}

#[test]
fn limited_load_distinguishes_absent_empty_and_oversized_versions()
-> Result<(), Box<dyn std::error::Error>> {
    let directory = tempfile::tempdir()?;
    let mut store = FileVersionStore::open(directory.path().join("versions.sqlite3"))?;
    let empty = store.put(b"")?;
    // Force the stored version to span several chunks.
    let bytes = vec![0xff; 128 * 1024];
    let version = store.put(&bytes)?;
    let missing = FileVersionId::new("opaque-id")?;

    assert_eq!(store.load_limited(&missing, 0)?, None);
    assert_eq!(store.load_limited(&empty, 0)?, Some(Vec::new()));
    for max_bytes in [0, bytes.len() - 1] {
        assert!(matches!(
            store.load_limited(&version, max_bytes),
            Err(FileVersionError::TooLarge {
                version: id,
                size_bytes,
                max_bytes: limit,
            }) if id == version && size_bytes == bytes.len() && limit == max_bytes
        ));
    }
    for max_bytes in [bytes.len(), usize::MAX] {
        assert_eq!(
            store.load_limited(&version, max_bytes)?.as_deref(),
            Some(bytes.as_slice())
        );
    }
    Ok(())
}

#[test]
fn pages_verify_even_corruption_outside_requested_range() -> Result<(), Box<dyn std::error::Error>>
{
    let directory = tempfile::tempdir()?;
    let database = directory.path().join("versions.sqlite3");
    let mut store = FileVersionStore::open(&database)?;
    let bytes = b"0123456789".repeat(120_000);
    let id = store.put(&bytes)?;
    let offset = 65_530;
    assert_eq!(
        store.load_page(&id, offset, 32)?,
        Some((bytes[offset..offset + 32].to_vec(), Some(offset + 32)))
    );
    assert_eq!(
        store.load_page(&id, bytes.len() - 2, 32)?,
        Some((bytes[bytes.len() - 2..].to_vec(), None))
    );
    let connection = Connection::open(&database)?;
    connection.execute(
        "UPDATE version_chunks SET bytes=zeroblob(length(bytes)) WHERE id=?1 AND position=1",
        [id.as_str()],
    )?;
    assert!(matches!(
        store.load_page(&id, 0, 32),
        Err(FileVersionError::ContentMismatch { .. })
    ));
    assert!(matches!(
        store.copy_verified(&id, &mut std::io::sink()),
        Err(FileVersionError::ContentMismatch { .. })
    ));
    Ok(())
}

#[test]
fn detects_corrupt_bytes_and_does_not_overwrite_them_on_put()
-> Result<(), Box<dyn std::error::Error>> {
    let directory = tempfile::tempdir()?;
    let database = directory.path().join("versions.sqlite3");
    let mut store = FileVersionStore::open(&database)?;
    let version = store.put(b"original")?;
    let connection = Connection::open(&database)?;
    connection.execute(
        "UPDATE version_chunks SET bytes = ?1 WHERE id = ?2 AND position = 0",
        params![b"modified".as_slice(), version.as_str()],
    )?;

    assert!(matches!(
        store.load(&version),
        Err(FileVersionError::ContentMismatch { version: id }) if id == version
    ));
    assert!(matches!(
        store.load_limited(&version, b"modified".len()),
        Err(FileVersionError::ContentMismatch { version: id }) if id == version
    ));
    assert!(matches!(
        store.put(b"original"),
        Err(FileVersionError::ContentMismatch { version: id }) if id == version
    ));
    let stored: Vec<u8> = connection.query_row(
        "SELECT bytes FROM version_chunks WHERE id = ?1 AND position = 0",
        [version.as_str()],
        |row| row.get(0),
    )?;
    assert_eq!(stored, b"modified");
    connection.execute(
        "UPDATE version_chunks SET bytes = zeroblob(0) WHERE id = ?1",
        [version.as_str()],
    )?;
    assert!(matches!(
        store.load_limited(&version, b"original".len()),
        Err(FileVersionError::ContentMismatch { version: id }) if id == version
    ));
    Ok(())
}

#[test]
fn history_references_can_resolve_versions_from_a_separate_database()
-> Result<(), Box<dyn std::error::Error>> {
    let directory = tempfile::tempdir()?;
    let history_database = directory.path().join("history.sqlite3");
    let version_database = directory.path().join("versions.sqlite3");
    let path = HistoryPath::new("notes")?;
    let workspace = HistoryWorkspaceId::new("worktree")?;
    let unresolved = FileVersionId::new("opaque-id")?;
    let mut history = FileHistoryStore::open(&history_database)?;
    let before = FileRevision {
        path: path.clone(),
        version: unresolved.clone(),
    };
    history.record(
        &ChangeSetId::new("create")?,
        &workspace,
        &[FileChange::Created {
            after: before.clone(),
        }],
    )?;

    let mut versions = FileVersionStore::open(&version_database)?;
    let version = versions.put(b"new content")?;
    history.record(
        &ChangeSetId::new("edit")?,
        &workspace,
        &[FileChange::Modified {
            before,
            after: FileRevision {
                path: path.clone(),
                version,
            },
        }],
    )?;
    drop(history);

    let history = FileHistoryStore::open(&history_database)?.history(&workspace, &path)?;
    let [created, edited] = history.as_slice() else {
        panic!("expected creation and edit records");
    };
    let Some(created_revision) = created.change.after() else {
        panic!("creation must have an after revision");
    };
    let Some(edited_revision) = edited.change.after() else {
        panic!("edit must have an after revision");
    };
    assert_eq!(created_revision.version, unresolved);
    assert_eq!(versions.load(&created_revision.version)?, None);
    assert_eq!(
        versions.load(&edited_revision.version)?.as_deref(),
        Some(b"new content".as_slice())
    );
    assert!(matches!(
        FileVersionStore::open(&history_database),
        Err(FileVersionError::NotVersionDatabase)
    ));
    assert!(matches!(
        FileHistoryStore::open(&version_database),
        Err(FileHistoryError::NotHistoryDatabase)
    ));
    Ok(())
}

#[test]
fn rejects_unknown_schema_versions_and_temporary_paths() -> Result<(), Box<dyn std::error::Error>> {
    for path in ["", ":memory:", "file::memory:?cache=shared"] {
        assert!(matches!(
            FileVersionStore::open(path),
            Err(FileVersionError::InvalidPath)
        ));
    }
    let directory = tempfile::tempdir()?;
    let database = directory.path().join("versions.sqlite3");
    drop(FileVersionStore::open(&database)?);
    Connection::open(&database)?.pragma_update(None, "user_version", 42)?;
    assert!(matches!(
        FileVersionStore::open(&database),
        Err(FileVersionError::UnsupportedSchemaVersion { found: 42 })
    ));
    Ok(())
}
