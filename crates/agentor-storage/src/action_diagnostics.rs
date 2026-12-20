//! Expiring diagnostic streams are separate from journal outcomes. The additive
//! schema is installed lazily; older journals and older readers remain valid.
use std::{io::Read, path::Path};

use rusqlite::{OpenFlags, OptionalExtension, TransactionBehavior, params};

use super::{APPLICATION_ID, PendingExternalAction};
use crate::database::{connect, validate_database};
use crate::{SessionId, SessionStore, StorageError};

// Same retention horizon as the project's daily runtime logs. Expiry is anchored
// to capture completion, never extended by reads.
const RETENTION_SECONDS: i64 = 14 * 24 * 60 * 60;
const CHUNK_BYTES: usize = 64 * 1024;
const ARCHIVE_BYTES: i64 = 512 * 1024 * 1024;
const MAX_STREAM_BYTES: i64 = 128 * 1024 * 1024;

impl PendingExternalAction {
    /// Atomically publishes a diagnostic stream without changing its attempt's outcome.
    /// `complete` means capture reached EOF without losing any bytes. The
    /// archive can retain a prefix and mark it incomplete at the stream limit.
    pub fn retain_diagnostic(
        &mut self,
        stream: &str,
        complete: bool,
        mut reader: impl Read,
    ) -> Result<u64, StorageError> {
        let tx = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        // The deletion transaction marks worker journal IDs instead of deleting
        // their attempts. Do not recreate diagnostic data after that boundary.
        let available: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM external_actions a WHERE a.id=?1
              AND (NOT ?2 OR EXISTS(SELECT 1 FROM session_catalog c WHERE c.id=a.session_id))
              AND NOT EXISTS(SELECT 1 FROM session_workers w WHERE w.id=a.session_id AND w.deleted=1))",
            params![self.id, self.catalogued_owner],
            |row| row.get(0),
        )?;
        if !available {
            return Err(StorageError::SessionUnavailable);
        }
        tx.execute_batch(
            "CREATE TABLE IF NOT EXISTS action_diagnostics (
                attempt INTEGER NOT NULL, stream TEXT NOT NULL,
                expires INTEGER NOT NULL, complete INTEGER NOT NULL, bytes INTEGER NOT NULL,
                PRIMARY KEY (attempt, stream)
             ) STRICT;
             CREATE INDEX IF NOT EXISTS action_diagnostics_expiry ON action_diagnostics(expires);
             CREATE TABLE IF NOT EXISTS action_diagnostic_chunks (
                attempt INTEGER NOT NULL, stream TEXT NOT NULL,
                offset INTEGER NOT NULL, data BLOB NOT NULL,
                PRIMARY KEY (attempt, stream, offset)
             ) STRICT;
             CREATE TRIGGER IF NOT EXISTS delete_diagnostic_chunks AFTER DELETE ON action_diagnostics
             BEGIN
               DELETE FROM action_diagnostic_chunks WHERE attempt=OLD.attempt AND stream=OLD.stream;
             END;
             CREATE TRIGGER IF NOT EXISTS delete_session_diagnostics AFTER DELETE ON session_catalog
             BEGIN
               DELETE FROM action_diagnostics WHERE attempt IN
                   (SELECT id FROM external_actions WHERE session_id=OLD.id OR session_id IN
                       (SELECT id FROM session_workers WHERE owner=OLD.id));
             END;",
        )?;
        tx.execute(
            "DELETE FROM action_diagnostics WHERE expires <= unixepoch()",
            [],
        )?;
        tx.execute(
            "INSERT INTO action_diagnostics VALUES (?1, ?2, unixepoch() + ?3, ?4, 0)",
            params![self.id, stream, RETENTION_SECONDS, complete],
        )?;
        let mut offset = 0_i64;
        let mut buffer = vec![0; CHUNK_BYTES];
        {
            let mut insert =
                tx.prepare("INSERT INTO action_diagnostic_chunks VALUES (?1, ?2, ?3, ?4)")?;
            loop {
                let mut read = 0;
                while read < buffer.len() {
                    match reader.read(&mut buffer[read..]) {
                        Ok(0) => break,
                        Ok(n) => read += n,
                        Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                        Err(error) => return Err(StorageError::DiagnosticRead(error)),
                    }
                }
                if offset == MAX_STREAM_BYTES && read != 0 {
                    tx.execute(
                        "UPDATE action_diagnostics SET complete=0 WHERE attempt=?1 AND stream=?2",
                        params![self.id, stream],
                    )?;
                    break;
                }
                if read == 0 {
                    break;
                }
                insert.execute(params![self.id, stream, offset, &buffer[..read]])?;
                offset = offset
                    .checked_add(read as i64)
                    .ok_or(StorageError::SessionUnavailable)?;
                if read < buffer.len() {
                    break;
                }
            }
        }
        tx.execute(
            "UPDATE action_diagnostics SET bytes=?3 WHERE attempt=?1 AND stream=?2",
            params![self.id, stream, offset],
        )?;
        enforce_archive_quota(&tx, Some(self.id), ARCHIVE_BYTES)?;
        tx.commit()?;
        Ok(offset as u64)
    }
}

impl SessionStore {
    /// Reads one page only for the exact journal owner. Missing, expired, and
    /// foreign streams are deliberately indistinguishable.
    pub fn diagnostic_page(
        path: &Path,
        session: &SessionId,
        workspace: &[u8],
        attempt: i64,
        stream: &str,
        offset: u64,
        limit: usize,
    ) -> Result<Option<(Vec<u8>, u64, bool)>, StorageError> {
        let mut connection = connect(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        let tx = connection.transaction()?;
        validate_database(&tx, APPLICATION_ID)?;
        if !table_exists(&tx)? {
            return Ok(None);
        }
        let Some((bytes, complete)) = tx.query_row(
            "SELECT d.bytes, d.complete FROM external_actions a JOIN action_diagnostics d ON d.attempt = a.id
             WHERE a.id=?1 AND a.workspace=?2 AND a.session_id=?3 AND d.stream=?4 AND d.expires > unixepoch()",
            params![attempt, workspace, session.as_str(), stream],
            |row| Ok((row.get::<_, i64>(0)?, row.get::<_, bool>(1)?)),
        ).optional()? else { return Ok(None) };
        let bytes = u64::try_from(bytes).map_err(|_| StorageError::DiagnosticCorrupt)?;
        if offset > bytes {
            return Err(StorageError::DiagnosticCursor);
        }
        let end = bytes.min(offset.saturating_add(limit as u64));
        let mut page = Vec::with_capacity((end - offset) as usize);
        if end > offset {
            let first_chunk = offset / CHUNK_BYTES as u64 * CHUNK_BYTES as u64;
            let mut statement = tx.prepare(
                "SELECT offset, data FROM action_diagnostic_chunks WHERE attempt=?1 AND stream=?2
                 AND offset>=?3 AND offset<?4 ORDER BY offset",
            )?;
            let mut chunks =
                statement.query(params![attempt, stream, first_chunk as i64, end as i64])?;
            while let Some(row) = chunks.next()? {
                let start = u64::try_from(row.get::<_, i64>(0)?)
                    .map_err(|_| StorageError::DiagnosticCorrupt)?;
                let data = row.get_ref(1)?.as_blob().map_err(rusqlite::Error::from)?;
                let from = offset.saturating_sub(start) as usize;
                let to = ((end - start) as usize).min(data.len());
                if start + from as u64 != offset + page.len() as u64 || from > to {
                    return Err(StorageError::DiagnosticCorrupt);
                }
                page.extend_from_slice(&data[from..to]);
            }
            if page.len() as u64 != end - offset {
                return Err(StorageError::DiagnosticCorrupt);
            }
        }
        Ok(Some((page, bytes, complete)))
    }
}

/// Maintenance on journal open, in addition to cleanup when saving streams.
/// Chunks are deleted; SQLite can reuse the freed pages for later writes.
pub(crate) fn prune_diagnostics(connection: &mut rusqlite::Connection) -> Result<(), StorageError> {
    let tx = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    if table_exists(&tx)? {
        tx.execute(
            "DELETE FROM action_diagnostics WHERE expires <= unixepoch()",
            [],
        )?;
        enforce_archive_quota(&tx, None, ARCHIVE_BYTES)?;
    }
    tx.commit()?;
    Ok(())
}

// Evict whole attempts, not bytes, so remaining cursors stay valid. The
// attempt being published is protected across its stdout/stderr writes.
fn enforce_archive_quota(
    tx: &rusqlite::Transaction<'_>,
    protect: Option<i64>,
    capacity: i64,
) -> rusqlite::Result<()> {
    let total: i64 = tx.query_row(
        "SELECT coalesce(sum(bytes), 0) FROM action_diagnostics",
        [],
        |row| row.get(0),
    )?;
    if total <= capacity {
        return Ok(());
    }
    tx.execute(
        "DELETE FROM action_diagnostics WHERE attempt IN (
            SELECT attempt FROM (
                SELECT attempt, sum(sum(bytes)) OVER (ORDER BY min(expires), attempt)
                    - sum(bytes) AS freed_before
                FROM action_diagnostics WHERE attempt IS NOT ?1 GROUP BY attempt
            ) WHERE freed_before < ?2
         )",
        params![protect, total - capacity],
    )?;
    Ok(())
}

#[test]
fn archive_quota_evicts_whole_attempts_but_preserves_new_output() -> rusqlite::Result<()> {
    let mut connection = rusqlite::Connection::open_in_memory()?;
    let tx = connection.transaction()?;
    tx.execute_batch(
        "CREATE TABLE action_diagnostics (attempt, stream, expires, bytes);
         INSERT INTO action_diagnostics VALUES
             (1, 'stdout', 1, 3), (1, 'stderr', 1, 2),
             (2, 'stdout', 2, 4), (3, 'stdout', 1, 6);",
    )?;
    enforce_archive_quota(&tx, Some(3), 10)?;
    let remaining: Vec<i64> = tx
        .prepare("SELECT attempt FROM action_diagnostics ORDER BY attempt")?
        .query_map([], |row| row.get(0))?
        .collect::<Result<_, _>>()?;
    assert_eq!(remaining, [2, 3]);
    Ok(())
}

#[test]
fn retained_diagnostic_expiry_and_owner_isolation() -> Result<(), Box<dyn std::error::Error>> {
    let tmp = tempfile::tempdir()?;
    let path = tmp.path().join("sessions.db");
    let mut store = SessionStore::open(&path)?;
    let owner = SessionId::new("owner")?;
    let other = SessionId::new("other")?;
    let page = |owner, workspace, id, offset| {
        SessionStore::diagnostic_page(&path, owner, workspace, id, "stdout", offset, CHUNK_BYTES)
    };
    let mut action = SessionStore::begin_external_action(&path, &owner, b"/workspace", b"intent")?;
    let id = action.id();
    assert_eq!(page(&owner, b"/workspace", id, 0)?, None);
    let diagnostic = vec![b'x'; CHUNK_BYTES * 2 + 1];
    action.retain_diagnostic("stdout", true, diagnostic.as_slice())?;
    action.finish(b"outcome")?;
    assert_eq!(
        page(&owner, b"/workspace", id, CHUNK_BYTES as u64 - 1)?
            .unwrap()
            .0,
        diagnostic[..CHUNK_BYTES]
    );
    assert!(matches!(
        page(&owner, b"/workspace", id, u64::MAX),
        Err(StorageError::DiagnosticCursor)
    ));
    assert_eq!(page(&other, b"/workspace", id, 0)?, None);
    assert_eq!(page(&owner, b"/foreign", id, 0)?, None);
    let expires_in: i64 = store.connection.query_row(
        "SELECT expires - unixepoch() FROM action_diagnostics",
        [],
        |row| row.get(0),
    )?;
    assert!((1..=RETENTION_SECONDS).contains(&expires_in));
    store
        .connection
        .execute("UPDATE action_diagnostics SET expires=unixepoch()", [])?;
    assert_eq!(page(&owner, b"/workspace", id, 0)?, None);
    prune_diagnostics(&mut store.connection)?;
    for table in ["action_diagnostics", "action_diagnostic_chunks"] {
        let count: i64 =
            store
                .connection
                .query_row(&format!("SELECT count(*) FROM {table}"), [], |row| {
                    row.get(0)
                })?;
        assert_eq!(count, 0);
    }
    assert_eq!(
        SessionStore::external_actions_existing(&path, &owner, b"/workspace")?[0]
            .outcome
            .as_deref(),
        Some(b"outcome".as_slice())
    );
    Ok(())
}

#[test]
fn deleting_a_conversation_removes_retained_output_but_not_attempts()
-> Result<(), Box<dyn std::error::Error>> {
    let tmp = tempfile::tempdir()?;
    let path = tmp.path().join("sessions.db");
    let mut store = SessionStore::open(&path)?;
    let owner = store.create_session("/workspace", "Conversation", None)?;
    let mut action =
        SessionStore::begin_external_action(&path, &owner.id, b"/workspace", b"intent")?;
    let id = action.id();
    let worker = store.worker_session(&owner.id, "editor")?;
    let mut late = SessionStore::begin_external_action(&path, &worker, b"/workspace", b"intent")?;
    let late_id = late.id();
    late.retain_diagnostic("stdout", true, &b"already retained"[..])?;
    action.retain_diagnostic("stderr", true, &b"failure in the middle"[..])?;
    let page =
        || SessionStore::diagnostic_page(&path, &owner.id, b"/workspace", id, "stderr", 0, 32);
    assert_eq!(
        page()?.map(|page| page.0),
        Some(b"failure in the middle".to_vec())
    );
    store.delete_session("/workspace", owner.number)?;
    assert_eq!(page()?, None);
    assert!(matches!(
        action.retain_diagnostic("stdout", true, &b"late owner output"[..]),
        Err(StorageError::SessionUnavailable)
    ));
    action.finish(b"outcome")?;
    assert!(matches!(
        late.retain_diagnostic("stderr", true, &b"late worker output"[..]),
        Err(StorageError::SessionUnavailable)
    ));
    late.finish(b"worker outcome")?;
    assert_eq!(
        SessionStore::diagnostic_page(&path, &worker, b"/workspace", late_id, "stdout", 0, 32)?,
        None
    );
    let chunks: i64 =
        store
            .connection
            .query_row("SELECT count(*) FROM action_diagnostic_chunks", [], |row| {
                row.get(0)
            })?;
    assert_eq!(chunks, 0);
    assert_eq!(
        SessionStore::external_actions_existing(&path, &owner.id, b"/workspace")?[0]
            .outcome
            .as_deref(),
        Some(b"outcome".as_slice())
    );
    Ok(())
}

fn table_exists(tx: &rusqlite::Transaction<'_>) -> rusqlite::Result<bool> {
    tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name='action_diagnostics')",
        [],
        |row| row.get(0),
    )
}
