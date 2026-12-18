use rusqlite::{Connection, OptionalExtension, params};

use super::{MemoryStore, begin_write, get_entry, insert_entry, scope_key, update_entry};
use crate::{AutomaticOutcome, MemoryEntry, MemoryError, MemoryId, MemoryScope, MemorySource};

impl MemoryStore {
    /// Applies an automatic observation to an exact scope and caller-supplied topic ID.
    /// Use the same ID for successive decisions about that topic, a stable source
    /// reference for retries of the same observation, and the original observation time.
    /// Only a newer `User` observation may change an existing automatic entry. Manual
    /// writes, deletions and all legacy v1 entries take precedence over automation.
    pub fn apply_automatic(&self, entry: &MemoryEntry) -> Result<AutomaticOutcome, MemoryError> {
        let transaction = begin_write(&self.connection)?;
        let outcome = apply(&transaction, entry)?;
        transaction.commit()?;
        Ok(outcome)
    }

    /// Commits observations from a single exchange together, in input order.
    pub fn apply_automatic_batch(
        &self,
        entries: &[MemoryEntry],
    ) -> Result<Vec<AutomaticOutcome>, MemoryError> {
        let transaction = begin_write(&self.connection)?;
        let outcomes = entries
            .iter()
            .map(|entry| apply(&transaction, entry))
            .collect::<Result<_, _>>()?;
        transaction.commit()?;
        Ok(outcomes)
    }

    /// Reports the storage-level automatic write preference for one exact scope.
    /// An unset preference enables writes; callers still enforce trust and permissions.
    pub fn automatic_enabled(&self, scope: &MemoryScope) -> Result<bool, MemoryError> {
        if super::schema_identity(&self.connection)?.1 == super::LEGACY_SCHEMA_VERSION {
            return Ok(true);
        }
        automatic_enabled(&self.connection, scope)
    }

    /// Sets the storage-level automatic write preference without changing existing entries.
    pub fn set_automatic_enabled(
        &self,
        scope: &MemoryScope,
        enabled: bool,
    ) -> Result<(), MemoryError> {
        let (kind, namespace, subject) = scope_key(scope);
        let tx = begin_write(&self.connection)?;
        if enabled {
            tx.execute(
                "DELETE FROM automatic_disabled
                 WHERE scope_kind = ?1 AND scope_namespace = ?2 AND scope_subject = ?3",
                params![kind, namespace, subject],
            )?;
            super::capture::initialize_scope(&tx, scope)?;
        } else {
            tx.execute(
                "INSERT INTO automatic_disabled VALUES (?1, ?2, ?3) ON CONFLICT DO NOTHING",
                params![kind, namespace, subject],
            )?;
            super::capture::discard_pending(&tx, scope)?;
        }
        tx.commit()?;
        Ok(())
    }
}

pub(super) fn apply(
    connection: &Connection,
    entry: &MemoryEntry,
) -> Result<AutomaticOutcome, MemoryError> {
    use AutomaticOutcome::{Disabled, Duplicate, Inserted, Protected, Stale, Unchanged, Updated};

    if !automatic_enabled(connection, &entry.scope)? {
        return Ok(Disabled);
    }
    let (kind, namespace, subject) = scope_key(&entry.scope);
    let id = entry.id.as_str();
    let identity = params![kind, namespace, subject, id];
    let watermark: Option<Option<i64>> = connection
        .query_row(
            "SELECT newest_at FROM automatic_topics
             WHERE scope_kind = ?1 AND scope_namespace = ?2 AND scope_subject = ?3 AND id = ?4",
            identity,
            |row| row.get(0),
        )
        .optional()?;
    let current = get_entry(connection, &entry.scope, &entry.id)?;
    if watermark == Some(None) || (watermark.is_none() && current.is_some()) {
        return Ok(Protected);
    }
    if current.as_ref() == Some(entry) {
        return Ok(Unchanged);
    }
    let time = entry.provenance.recorded_at_unix_ms;
    let source = entry.provenance.source;
    let same_fact = current
        .as_ref()
        .is_some_and(|current| current.text == entry.text && current.provenance.source == source);
    if current.is_some() && !same_fact && source != MemorySource::User {
        return Ok(Protected);
    }

    // Remember provenance even for deduplicated/older observations: a replay with
    // a recomputed timestamp must not become new just because the live text changed.
    if let Some(reference) = &entry.provenance.reference {
        let first_seen = connection.execute(
            "INSERT INTO automatic_receipts VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT DO NOTHING",
            params![kind, namespace, subject, id, source.as_str(), reference],
        )?;
        if first_seen == 0 {
            return Ok(if same_fact { Unchanged } else { Stale });
        }
    }
    if watermark.flatten().is_some_and(|newest| time <= newest) {
        return Ok(if same_fact { Unchanged } else { Stale });
    }

    if current.is_none()
        && source == MemorySource::Hypothesis
        && redundant_hypothesis(connection, entry)?
    {
        return Ok(Duplicate);
    }

    // A confirmed decision supersedes an identical automatically captured hypothesis.
    // Manual notes (including hypotheses edited by the operator) are never removed.
    if !same_fact && source == MemorySource::User {
        let obsolete: Option<String> = connection
            .query_row(
                "SELECT e.id FROM entries e JOIN automatic_topics a
               USING (scope_kind, scope_namespace, scope_subject, id)
             WHERE e.scope_kind = ?1 AND e.scope_namespace = ?2 AND e.scope_subject = ?3
               AND e.text = ?4 AND e.source = 'hypothesis' AND a.newest_at IS NOT NULL",
                params![kind, namespace, subject, entry.text],
                |row| row.get(0),
            )
            .optional()?;
        if let Some(id) = obsolete {
            let id = MemoryId::new(id)?;
            connection.execute(
                "DELETE FROM entries WHERE scope_kind = ?1 AND scope_namespace = ?2
                   AND scope_subject = ?3 AND id = ?4",
                params![kind, namespace, subject, id.as_str()],
            )?;
            protect_topic(connection, &entry.scope, &id)?;
        }
    }
    let outcome = if same_fact {
        Unchanged
    } else {
        let result = if current.is_some() {
            update_entry(
                connection,
                &entry.scope,
                &entry.id,
                &entry.text,
                &entry.provenance,
            )
            .map(|_| Updated)
        } else {
            insert_entry(connection, entry).map(|()| Inserted)
        };
        match result {
            Err(MemoryError::DuplicateEntry) => return Ok(Duplicate),
            other => other?,
        }
    };
    connection.execute(
        "INSERT INTO automatic_topics VALUES (?1, ?2, ?3, ?4, ?5)
         ON CONFLICT DO UPDATE SET newest_at = excluded.newest_at",
        params![kind, namespace, subject, id, time],
    )?;
    Ok(outcome)
}

// Formatting-only equivalence for recent short notes. Preserve word order,
// negation, numbers and punctuation with meaning inside the sentence.
fn hypothesis_key(text: &str) -> String {
    text.trim()
        .trim_end_matches('.')
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

fn redundant_hypothesis(connection: &Connection, entry: &MemoryEntry) -> Result<bool, MemoryError> {
    let (kind, namespace, subject) = scope_key(&entry.scope);
    if entry.text.len() > 512 {
        return Ok(false);
    }
    let key = hypothesis_key(&entry.text);
    if key.is_empty() {
        return Ok(false);
    }
    let mut query = connection.prepare(
        "SELECT text FROM entries WHERE scope_kind = ?1 AND scope_namespace = ?2
          AND scope_subject = ?3 AND length(CAST(text AS BLOB)) <= 512
          ORDER BY recorded_at_unix_ms DESC, id LIMIT 128",
    )?;
    let rows = query.query_map(params![kind, namespace, subject], |row| {
        row.get::<_, String>(0)
    })?;
    for row in rows {
        if hypothesis_key(&row?) == key {
            return Ok(true);
        }
    }
    Ok(false)
}

pub(super) fn protected_topic(
    connection: &Connection,
    scope: &MemoryScope,
    id: &MemoryId,
) -> Result<bool, MemoryError> {
    let (kind, namespace, subject) = scope_key(scope);
    Ok(connection.query_row(
        "SELECT EXISTS (SELECT 1 FROM automatic_topics WHERE scope_kind = ?1 AND scope_namespace = ?2 AND scope_subject = ?3 AND id = ?4 AND newest_at IS NULL)",
        params![kind, namespace, subject, id.as_str()], |row| row.get(0),
    )?)
}

pub(super) fn automatic_enabled(
    connection: &Connection,
    scope: &MemoryScope,
) -> Result<bool, MemoryError> {
    let (kind, namespace, subject) = scope_key(scope);
    Ok(connection.query_row(
        "SELECT NOT EXISTS (SELECT 1 FROM automatic_disabled
         WHERE scope_kind = ?1 AND scope_namespace = ?2 AND scope_subject = ?3)",
        params![kind, namespace, subject],
        |row| row.get(0),
    )?)
}

// Call only within the same write transaction as the manual operation.
pub(super) fn protect_topic(
    connection: &Connection,
    scope: &MemoryScope,
    id: &MemoryId,
) -> Result<(), MemoryError> {
    let (kind, namespace, subject) = scope_key(scope);
    let identity = params![kind, namespace, subject, id.as_str()];
    connection.execute(
        "INSERT INTO automatic_topics VALUES (?1, ?2, ?3, ?4, NULL)
         ON CONFLICT DO UPDATE SET newest_at = NULL",
        identity,
    )?;
    // Once the key is protected, retaining old source references is unnecessary.
    connection.execute(
        "DELETE FROM automatic_receipts
         WHERE scope_kind = ?1 AND scope_namespace = ?2 AND scope_subject = ?3 AND id = ?4",
        identity,
    )?;
    Ok(())
}

pub(super) fn initialize(connection: &Connection) -> Result<(), MemoryError> {
    // No inference from legacy IDs or provenance: a v1 entry might have been edited.
    connection.execute_batch(
        "CREATE TABLE automatic_topics (
             scope_kind TEXT NOT NULL,
             scope_namespace TEXT NOT NULL,
             scope_subject TEXT NOT NULL,
             id TEXT NOT NULL,
             newest_at INTEGER,
             PRIMARY KEY (scope_kind, scope_namespace, scope_subject, id)
         ) STRICT;
         CREATE TABLE automatic_receipts (
             scope_kind TEXT NOT NULL,
             scope_namespace TEXT NOT NULL,
             scope_subject TEXT NOT NULL,
             id TEXT NOT NULL,
             source TEXT NOT NULL,
             source_reference TEXT NOT NULL,
             PRIMARY KEY (scope_kind, scope_namespace, scope_subject, id, source, source_reference)
         ) STRICT;
         CREATE TABLE automatic_disabled (
             scope_kind TEXT NOT NULL,
             scope_namespace TEXT NOT NULL,
             scope_subject TEXT NOT NULL,
             PRIMARY KEY (scope_kind, scope_namespace, scope_subject)
         ) STRICT;",
    )?;
    Ok(())
}
