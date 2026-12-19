use std::path::Path;

use rusqlite::{Connection, OpenFlags, TransactionBehavior, params};

use super::APPLICATION_ID;
use crate::database::{connect, validate_database};
use crate::{SessionId, SessionStore, StorageError};

/// Durable metadata for one attempt. The application defines both payloads.
/// An absent outcome means no result of the attempt was committed.
pub struct ExternalActionRecord {
    pub id: i64,
    pub intent: Vec<u8>,
    pub outcome: Option<Vec<u8>>,
}

/// Owns the right to record the outcome of a single committed intent. Dropping
/// this handle leaves an unresolved intent; it does not assert a result.
pub struct PendingExternalAction {
    connection: Connection,
    id: i64,
    catalogued_owner: bool,
}

#[path = "action_diagnostics.rs"]
mod diagnostics;
pub(super) use diagnostics::prune_diagnostics;

impl PendingExternalAction {
    /// Journal-local identity, usable to link related attempts in payloads.
    pub fn id(&self) -> i64 {
        self.id
    }

    pub fn finish(&self, outcome: &[u8]) -> Result<(), StorageError> {
        let updated = self.connection.execute(
            "UPDATE external_actions SET outcome = ?1 WHERE id = ?2 AND outcome IS NULL",
            params![outcome, self.id],
        )?;
        if updated != 1 {
            return Err(StorageError::SessionUnavailable);
        }
        Ok(())
    }
}

impl SessionStore {
    /// Commits an intent before returning a handle. A first turn can record an
    /// attempt before its session snapshot exists. Does not create a database.
    pub fn begin_external_action(
        path: &Path,
        session: &SessionId,
        workspace: &[u8],
        intent: &[u8],
    ) -> Result<PendingExternalAction, StorageError> {
        Self::begin_action(path, session, workspace, intent, None, |_| Ok(true))?
            .ok_or(StorageError::SessionUnavailable)
    }

    /// Atomically verify the checkpoint and inspect prior attempts before admitting work.
    /// `inspect` sees only attempts for this owner, under the same write transaction.
    pub fn begin_checkpoint_action(
        path: &Path,
        session: &SessionId,
        workspace: &[u8],
        intent: &[u8],
        expected: &crate::SessionPayload,
        inspect: impl FnOnce(Vec<ExternalActionRecord>) -> Result<bool, StorageError>,
    ) -> Result<Option<PendingExternalAction>, StorageError> {
        Self::begin_action(path, session, workspace, intent, Some(expected), inspect)
    }

    fn begin_action(
        path: &Path,
        session: &SessionId,
        workspace: &[u8],
        intent: &[u8],
        expected: Option<&crate::SessionPayload>,
        inspect: impl FnOnce(Vec<ExternalActionRecord>) -> Result<bool, StorageError>,
    ) -> Result<Option<PendingExternalAction>, StorageError> {
        let mut connection = connect(path, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
        connection.pragma_update(None, "synchronous", "FULL")?;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        validate_database(&transaction, APPLICATION_ID)?;
        if let Some(expected) = expected {
            let matches: bool = transaction.query_row(
                "SELECT EXISTS(SELECT 1 FROM sessions WHERE id=?1 AND payload_version=?2 AND payload=?3)",
                params![session.as_str(), expected.version, expected.bytes],
                |row| row.get(0),
            )?;
            if !matches {
                return Err(StorageError::SessionUnavailable);
            }
            if !inspect(read_actions(&transaction, session, workspace)?)? {
                return Ok(None);
            }
        }
        let catalogued_owner = transaction.query_row(
            "SELECT EXISTS(SELECT 1 FROM session_catalog WHERE id=?1)",
            [session.as_str()],
            |row| row.get(0),
        )?;
        let id = transaction.query_row(
            "INSERT INTO external_actions (session_id, workspace, intent)
             VALUES (?1, ?2, ?3) RETURNING id",
            params![session.as_str(), workspace, intent],
            |row| row.get(0),
        )?;
        transaction.commit()?;
        Ok(Some(PendingExternalAction {
            connection,
            id,
            catalogued_owner,
        }))
    }

    /// Reads attempts in commit order for the exact workspace and session.
    pub fn external_actions_existing(
        path: &Path,
        session: &SessionId,
        workspace: &[u8],
    ) -> Result<Vec<ExternalActionRecord>, StorageError> {
        let mut connection = connect(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        let transaction = connection.transaction()?;
        validate_database(&transaction, APPLICATION_ID)?;
        let records = read_actions(&transaction, session, workspace)?;
        transaction.commit()?;
        Ok(records)
    }
}

pub(super) fn read_actions(
    transaction: &rusqlite::Transaction<'_>,
    session: &SessionId,
    workspace: &[u8],
) -> Result<Vec<ExternalActionRecord>, StorageError> {
    let mut statement = transaction.prepare(
        "SELECT id, intent, outcome FROM external_actions
                 WHERE workspace = ?1 AND session_id = ?2 ORDER BY id",
    )?;
    let rows = statement.query_map(params![workspace, session.as_str()], |row| {
        Ok(ExternalActionRecord {
            id: row.get(0)?,
            intent: row.get(1)?,
            outcome: row.get(2)?,
        })
    })?;
    Ok(rows.collect::<Result<Vec<_>, _>>()?)
}
