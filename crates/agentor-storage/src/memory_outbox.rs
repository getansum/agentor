//! A terminal snapshot and its outbox record share a transaction. A consumer
//! acknowledges only after the destination has durably accepted or refused it.
use rusqlite::{OpenFlags, OptionalExtension, Transaction, params};
use std::path::Path;

use super::{APPLICATION_ID, SessionStore, connect, validate_database};
use crate::{SessionId, StorageError};

pub(super) fn insert(
    tx: &Transaction<'_>,
    id: &SessionId,
    (workspace, turn, payload): (&[u8], &str, &[u8]),
) -> rusqlite::Result<()> {
    // Additive to legacy session databases; no on-disk snapshot format changes.
    tx.execute_batch(
        "CREATE TABLE IF NOT EXISTS memory_outbox (
           seq INTEGER PRIMARY KEY AUTOINCREMENT, session_id TEXT NOT NULL,
           workspace BLOB NOT NULL, turn TEXT NOT NULL, payload BLOB NOT NULL,
           UNIQUE(session_id, workspace, turn)
         ) STRICT;
         CREATE INDEX IF NOT EXISTS memory_outbox_order ON memory_outbox(session_id, workspace, seq);
         CREATE TRIGGER IF NOT EXISTS memory_outbox_delete AFTER DELETE ON sessions
         BEGIN DELETE FROM memory_outbox WHERE session_id=OLD.id; END;",
    )?;
    tx.execute(
        "INSERT INTO memory_outbox(session_id,workspace,turn,payload) VALUES (?1,?2,?3,?4)",
        params![id.as_str(), workspace, turn, payload],
    )?;
    Ok(())
}

impl SessionStore {
    /// Read one record for this conversation without upgrading an old database.
    pub fn pending_memory_capture(
        path: &Path,
        id: &SessionId,
        workspace: &[u8],
    ) -> Result<Option<(i64, Vec<u8>)>, StorageError> {
        Self::pending_memory_capture_after(path, id, workspace, 0)
    }

    /// Scan past an unreadable record without removing its recovery evidence.
    pub fn pending_memory_capture_after(
        path: &Path,
        id: &SessionId,
        workspace: &[u8],
        after: i64,
    ) -> Result<Option<(i64, Vec<u8>)>, StorageError> {
        let mut connection = connect(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        let tx = connection.transaction()?;
        validate_database(&tx, APPLICATION_ID)?;
        let exists: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name='memory_outbox')",
            [],
            |row| row.get(0),
        )?;
        if !exists {
            return Ok(None);
        }
        Ok(tx.query_row(
            "SELECT seq,payload FROM memory_outbox WHERE session_id=?1 AND workspace=?2 AND seq>?3 ORDER BY seq LIMIT 1",
            params![id.as_str(), workspace, after],
            |row| Ok((row.get(0)?, row.get(1)?)),
        ).optional()?)
    }

    /// Idempotent acknowledgement; sequence IDs are never reused in this database.
    pub fn acknowledge_memory_capture(
        path: &Path,
        id: &SessionId,
        workspace: &[u8],
        seq: i64,
    ) -> Result<(), StorageError> {
        let mut connection = connect(path, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
        let tx = connection.transaction()?;
        validate_database(&tx, APPLICATION_ID)?;
        tx.execute(
            "DELETE FROM memory_outbox WHERE session_id=?1 AND workspace=?2 AND seq=?3",
            params![id.as_str(), workspace, seq],
        )?;
        tx.commit()?;
        Ok(())
    }
}
