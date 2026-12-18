mod background;

use rusqlite::{Connection, TransactionBehavior, params};

use super::{MemoryStore, delete_entry, read_entry, scope_key};
use crate::{MemoryEntry, MemoryError, MemoryId, MemoryScope, MemorySource};

/// Two existing entries in one exact scope, selected for human review.
pub struct ConsolidationPreview {
    retained: MemoryEntry,
    redundant: MemoryEntry,
}

impl ConsolidationPreview {
    pub fn retained(&self) -> &MemoryEntry {
        &self.retained
    }

    pub fn redundant(&self) -> &MemoryEntry {
        &self.redundant
    }
}

impl MemoryStore {
    /// Reads a pair by ID in one statement, with no transaction held for review.
    /// Returns `None` if either entry is absent or exceeds the preview size limits.
    /// The retained entry may be a user statement; the redundant entry must be a
    /// model observation. The caller decides if the observations describe the same fact.
    pub fn preview_consolidation(
        &self,
        scope: &MemoryScope,
        retain: &MemoryId,
        retire: &MemoryId,
    ) -> Result<Option<ConsolidationPreview>, MemoryError> {
        if retain == retire {
            return Err(MemoryError::SameConsolidationEntry);
        }
        if *scope == MemoryScope::User {
            return Err(MemoryError::ProtectedConsolidationEntry);
        }
        let Some(preview) = read_pair(&self.connection, scope, retain, retire)? else {
            return Ok(None);
        };
        if preview.redundant.provenance.source == MemorySource::User {
            return Err(MemoryError::ProtectedConsolidationEntry);
        }
        Ok(Some(preview))
    }

    /// Applies a preview from this database. Returns `false` if either entry
    /// changed or disappeared. Both comparisons and deletion run in one transaction.
    /// The retained entry is untouched; this operation never writes new text or
    /// recreates a missing entry. Comparisons are by stored values.
    pub fn apply_consolidation(
        &mut self,
        preview: ConsolidationPreview,
    ) -> Result<bool, MemoryError> {
        let scope = &preview.retained.scope;
        let retain = &preview.retained.id;
        let retire = &preview.redundant.id;
        let transaction = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let matches = read_pair(&transaction, scope, retain, retire)?.is_some_and(|current| {
            current.retained == preview.retained && current.redundant == preview.redundant
        });
        if !matches {
            return Ok(false);
        }
        let deleted = delete_entry(&transaction, scope, retire)?;
        transaction.commit()?;
        Ok(deleted)
    }
}

fn read_pair(
    connection: &Connection,
    scope: &MemoryScope,
    retain: &MemoryId,
    retire: &MemoryId,
) -> Result<Option<ConsolidationPreview>, MemoryError> {
    if retain.as_str().len() > 512 || retire.as_str().len() > 512 {
        return Ok(None);
    }
    let (kind, namespace, subject) = scope_key(scope);
    let mut statement = connection.prepare(
        "SELECT id, text, source, source_reference, recorded_at_unix_ms
         FROM entries
         WHERE scope_kind = ?1 AND scope_namespace = ?2 AND scope_subject = ?3
           AND id IN (?4, ?5)
           AND length(CAST(text AS BLOB)) <= 4096
           AND length(CAST(coalesce(source_reference, '') AS BLOB)) <= 512
         ORDER BY id <> ?4",
    )?;
    let mut rows = statement.query_map(
        params![kind, namespace, subject, retain.as_str(), retire.as_str()],
        |row| read_entry(row, scope),
    )?;
    match (rows.next().transpose()?, rows.next().transpose()?) {
        (Some(retained), Some(redundant)) => Ok(Some(ConsolidationPreview {
            retained,
            redundant,
        })),
        _ => Ok(None),
    }
}
