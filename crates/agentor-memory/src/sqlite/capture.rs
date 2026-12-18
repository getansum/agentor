//! Only policy-filtered observations enter the queue. Keep a turn receipt after
//! consuming its payload so a retry cannot resurrect deleted or disabled work.

use rusqlite::{Connection, OptionalExtension, params};

use super::{MemoryStore, automatic, begin_write, read_entry, scope_key, searchable_text};
use crate::{AutomaticOutcome, MemoryEntry, MemoryError, MemoryScope, MemorySource};

#[derive(Debug, Eq, PartialEq)]
pub enum CaptureAdmission {
    Queued,
    AlreadySeen,
    Disabled,
}

/// Committed progress in one turn, counting protected and duplicate rows too.
pub struct CaptureBatch {
    pub turn: String,
    pub cursor: i64,
    pub outcomes: Vec<(MemorySource, AutomaticOutcome)>,
}

pub(super) fn initialize(connection: &Connection) -> rusqlite::Result<()> {
    connection.execute_batch(
        "ALTER TABLE entries ADD COLUMN source_digest BLOB;
         CREATE TABLE capture_turns (
            seq INTEGER PRIMARY KEY, scope_kind TEXT NOT NULL, scope_namespace TEXT NOT NULL,
            scope_subject TEXT NOT NULL, turn TEXT NOT NULL, observed INTEGER NOT NULL,
            cursor INTEGER NOT NULL DEFAULT 0, total INTEGER NOT NULL,
            UNIQUE(scope_kind, scope_namespace, scope_subject, turn)
         ) STRICT;
         CREATE INDEX capture_order ON capture_turns(scope_kind, scope_namespace, scope_subject, seq);
         CREATE INDEX capture_ready ON capture_turns(scope_kind, scope_namespace, scope_subject, seq)
            WHERE cursor < total;
         CREATE TABLE capture_pending (
            seq INTEGER NOT NULL REFERENCES capture_turns(seq), position INTEGER NOT NULL,
            id TEXT NOT NULL, text TEXT NOT NULL, source TEXT NOT NULL, reference TEXT NOT NULL,
            PRIMARY KEY(seq, position)
         ) STRICT;",
    )
}

pub(super) fn initialize_permits(connection: &Connection) -> rusqlite::Result<()> {
    connection.execute_batch(
        "CREATE TABLE capture_permits (
            scope_kind TEXT NOT NULL, scope_namespace TEXT NOT NULL, scope_subject TEXT NOT NULL,
            permit BLOB NOT NULL, observed INTEGER NOT NULL,
            PRIMARY KEY(scope_kind, scope_namespace, scope_subject)
         ) STRICT;
         CREATE INDEX capture_observed ON capture_turns(scope_kind, scope_namespace, scope_subject, observed);",
    )
}

pub(super) fn discard_pending(tx: &Connection, scope: &MemoryScope) -> rusqlite::Result<()> {
    let (kind, namespace, subject) = scope_key(scope);
    let key = params![kind, namespace, subject];
    tx.execute(
        "DELETE FROM capture_permits WHERE scope_kind=?1 AND scope_namespace=?2 AND scope_subject=?3",
        key,
    )?;
    tx.execute(
        "DELETE FROM capture_pending WHERE seq IN (SELECT seq FROM capture_turns
         WHERE scope_kind=?1 AND scope_namespace=?2 AND scope_subject=?3 AND cursor < total)",
        key,
    )?;
    tx.execute(
        "UPDATE capture_turns SET total=cursor WHERE scope_kind=?1 AND scope_namespace=?2
         AND scope_subject=?3 AND cursor < total",
        key,
    )?;
    Ok(())
}

pub(super) fn initialize_scope(
    connection: &Connection,
    scope: &MemoryScope,
) -> Result<(), MemoryError> {
    let (kind, namespace, subject) = scope_key(scope);
    connection.execute(
        "INSERT OR IGNORE INTO capture_permits VALUES (?1,?2,?3,randomblob(16),0)",
        params![kind, namespace, subject],
    )?;
    Ok(())
}

impl MemoryStore {
    /// Seed a durable scope generation before a turn needs to reserve an order.
    pub fn initialize_capture_scope(&self, scope: &MemoryScope) -> Result<(), MemoryError> {
        initialize_scope(&self.connection, scope)
    }

    /// Read the generation and ordering watermark without taking a writer lock.
    pub fn capture_anchor(
        &self,
        scope: &MemoryScope,
    ) -> Result<Option<([u8; 16], i64)>, MemoryError> {
        let tx = self.connection.unchecked_transaction()?;
        if !automatic::automatic_enabled(&tx, scope)? {
            return Ok(None);
        }
        let (kind, namespace, subject) = scope_key(scope);
        Ok(tx
            .query_row(
                "SELECT permit,max(observed,coalesce((SELECT max(observed) FROM capture_turns
              WHERE scope_kind=?1 AND scope_namespace=?2 AND scope_subject=?3),0))
             FROM capture_permits WHERE scope_kind=?1 AND scope_namespace=?2 AND scope_subject=?3",
                params![kind, namespace, subject],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?)
    }

    /// Reserve observation order before the session commits. A disable revokes
    /// the permit for this exact database and scope, including after re-enable.
    pub fn reserve_capture(
        &self,
        scope: &MemoryScope,
        observed: i64,
    ) -> Result<Option<([u8; 16], i64)>, MemoryError> {
        self.reserve_capture_matching(scope, observed, None)
    }

    pub fn reserve_capture_matching(
        &self,
        scope: &MemoryScope,
        observed: i64,
        expected: Option<&[u8; 16]>,
    ) -> Result<Option<([u8; 16], i64)>, MemoryError> {
        let tx = begin_write(&self.connection)?;
        if !automatic::automatic_enabled(&tx, scope)? {
            return Ok(None);
        }
        let (kind, namespace, subject) = scope_key(scope);
        if let Some(expected) = expected {
            let actual: Option<[u8; 16]> = tx.query_row(
                "SELECT permit FROM capture_permits WHERE scope_kind=?1 AND scope_namespace=?2 AND scope_subject=?3",
                params![kind, namespace, subject], |row| row.get(0),
            ).optional()?;
            if actual.as_ref() != Some(expected) {
                return Ok(None);
            }
        }
        let permit = tx.query_row(
            "INSERT INTO capture_permits VALUES (?1,?2,?3,randomblob(16),max(?4,coalesce((
                SELECT max(observed)+1 FROM capture_turns
                WHERE scope_kind=?1 AND scope_namespace=?2 AND scope_subject=?3),?4)))
             ON CONFLICT DO UPDATE SET observed=max(capture_permits.observed+1,excluded.observed)
             RETURNING permit,observed",
            params![kind, namespace, subject, observed],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        tx.commit()?;
        Ok(Some(permit))
    }

    /// Atomically admit one completed exchange, already folded by topic. Its
    /// first admission fixes the payload and observation time across restarts.
    pub fn enqueue_capture(
        &self,
        scope: &MemoryScope,
        turn: &str,
        entries: &[MemoryEntry],
    ) -> Result<CaptureAdmission, MemoryError> {
        self.enqueue(scope, turn, entries, None, None)
    }

    /// Admit a committed journal intent only if its original permit is still valid.
    pub fn enqueue_reserved_capture(
        &self,
        scope: &MemoryScope,
        turn: &str,
        entries: &[MemoryEntry],
        permit: &[u8; 16],
    ) -> Result<CaptureAdmission, MemoryError> {
        self.enqueue(scope, turn, entries, Some(permit), None)
    }

    /// Retry an unreserved observation without giving it precedence over
    /// observations admitted after the original read snapshot.
    pub fn enqueue_deferred_capture(
        &self,
        scope: &MemoryScope,
        turn: &str,
        entries: &[MemoryEntry],
        permit: &[u8; 16],
        watermark: i64,
    ) -> Result<CaptureAdmission, MemoryError> {
        self.enqueue(scope, turn, entries, Some(permit), Some(watermark))
    }

    fn enqueue(
        &self,
        scope: &MemoryScope,
        turn: &str,
        entries: &[MemoryEntry],
        permit: Option<&[u8; 16]>,
        watermark: Option<i64>,
    ) -> Result<CaptureAdmission, MemoryError> {
        if turn.trim().is_empty()
            || entries.is_empty()
            || entries.iter().any(|e| {
                &e.scope != scope
                    || e.provenance
                        .reference
                        .as_deref()
                        .is_none_or(|s| s.trim().is_empty())
            })
        {
            return Err(MemoryError::InvalidCapture);
        }
        let tx = begin_write(&self.connection)?;
        let (kind, namespace, subject) = scope_key(scope);
        let current_permit: Option<([u8; 16], i64)> = tx
            .query_row(
                "SELECT permit,observed FROM capture_permits
             WHERE scope_kind=?1 AND scope_namespace=?2 AND scope_subject=?3",
                params![kind, namespace, subject],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        let mut enabled = automatic::automatic_enabled(&tx, scope)?
            && permit.is_none_or(|expected| {
                current_permit
                    .as_ref()
                    .is_some_and(|(actual, _)| expected == actual)
            });
        // Replays keep the original observation order, not the retry time.
        let observed = entries[0].provenance.recorded_at_unix_ms;
        let observed = if permit.is_none() {
            let latest: Option<i64> = tx.query_row(
                "SELECT max(observed) FROM capture_turns WHERE scope_kind=?1 AND scope_namespace=?2 AND scope_subject=?3",
                params![kind, namespace, subject], |row| row.get(0),
            )?;
            latest
                .into_iter()
                .chain(current_permit.map(|(_, time)| time))
                .fold(observed, |time, previous| time.max(previous + 1))
        } else {
            observed
        };
        if let Some(watermark) = watermark {
            let latest: Option<i64> = tx.query_row(
                "SELECT max(observed) FROM capture_turns WHERE scope_kind=?1 AND scope_namespace=?2 AND scope_subject=?3",
                params![kind, namespace, subject], |row| row.get(0),
            )?;
            enabled &=
                current_permit.is_some_and(|(_, time)| time.max(latest.unwrap_or(0)) == watermark);
        }
        let total = if enabled {
            i64::try_from(entries.len()).map_err(|_| MemoryError::InvalidCapture)?
        } else {
            0
        };
        if tx.execute(
            "INSERT INTO capture_turns(scope_kind,scope_namespace,scope_subject,turn,observed,total)
             VALUES (?1,?2,?3,?4,?5,?6)
             ON CONFLICT DO NOTHING",
            params![kind, namespace, subject, turn, observed, total],
        )? == 0 {
            return Ok(CaptureAdmission::AlreadySeen);
        }
        let seq = tx.last_insert_rowid();
        if enabled && watermark.is_some() {
            tx.execute(
                "UPDATE capture_permits SET observed=?4 WHERE scope_kind=?1 AND scope_namespace=?2 AND scope_subject=?3",
                params![kind, namespace, subject, observed],
            )?;
        }
        for (position, entry) in (0..total).zip(entries) {
            searchable_text(&entry.text)?;
            tx.execute(
                "INSERT INTO capture_pending VALUES (?1,?2,?3,?4,?5,?6)",
                params![
                    seq,
                    position,
                    entry.id.as_str(),
                    entry.text,
                    entry.provenance.source.as_str(),
                    entry.provenance.reference
                ],
            )?;
        }
        tx.commit()?;
        Ok(if enabled {
            CaptureAdmission::Queued
        } else {
            CaptureAdmission::Disabled
        })
    }

    /// Drain at most 16 candidates from the oldest pending turn. Cancellation
    /// rolls back the page and returns `None`, as does an empty queue. The
    /// callback runs inside the write transaction and must not reenter it.
    pub fn resume_capture(
        &self,
        scope: &MemoryScope,
        cancelled: impl Fn() -> bool,
    ) -> Result<Option<CaptureBatch>, MemoryError> {
        let tx = begin_write(&self.connection)?;
        let (kind, namespace, subject) = scope_key(scope);
        let next: Option<(i64, String, i64, i64)> = tx
            .query_row(
                "SELECT seq,turn,cursor,observed FROM capture_turns WHERE scope_kind=?1
             AND scope_namespace=?2 AND scope_subject=?3 AND cursor < total ORDER BY seq LIMIT 1",
                params![kind, namespace, subject],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .optional()?;
        let Some((seq, turn, cursor, observed)) = next else {
            return Ok(None);
        };
        let entries = tx
            .prepare(
                "SELECT id,text,source,reference,?3 FROM capture_pending
             WHERE seq=?1 AND position>=?2 ORDER BY position LIMIT 16",
            )?
            .query_map(params![seq, cursor, observed], |r| read_entry(r, scope))?
            .collect::<Result<Vec<_>, _>>()?;
        if entries.is_empty() {
            return Err(MemoryError::InvalidCapture);
        }
        let mut outcomes = Vec::new();
        for entry in entries {
            if cancelled() {
                return Ok(None);
            }
            outcomes.push((entry.provenance.source, automatic::apply(&tx, &entry)?));
        }
        let cursor = cursor + outcomes.len() as i64;
        tx.execute(
            "DELETE FROM capture_pending WHERE seq=?1 AND position<?2",
            params![seq, cursor],
        )?;
        tx.execute(
            "UPDATE capture_turns SET cursor=?2 WHERE seq=?1",
            params![seq, cursor],
        )?;
        if cancelled() {
            return Ok(None);
        }
        tx.commit()?;
        Ok(Some(CaptureBatch {
            turn,
            cursor,
            outcomes,
        }))
    }
}
