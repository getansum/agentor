//! Bounded history pass. Look up punctuation variants via the existing unique
//! (scope, text) index instead of comparing every possible pair of entries.
use super::{delete_entry, read_pair, scope_key};
use crate::{MemoryError, MemoryId, MemoryScope, MemorySource, MemoryStore};
use rusqlite::{Connection, OptionalExtension, params};

const PAGE: usize = 32;

impl MemoryStore {
    /// Inspect one page of stored notes. Returns the number of retired automatic
    /// hypotheses. Cancellation rolls back both deletions and the scan cursor.
    pub fn consolidate_history_page(
        &self,
        scope: &MemoryScope,
        cancelled: impl Fn() -> bool,
    ) -> Result<usize, MemoryError> {
        if matches!(scope, MemoryScope::User) || cancelled() {
            return Ok(0);
        }
        let tx = super::super::begin_write(&self.connection)?;
        if !super::super::automatic::automatic_enabled(&tx, scope)? {
            return Ok(0);
        }
        let (kind, namespace, subject) = scope_key(scope);
        tx.execute_batch(
            "CREATE TABLE IF NOT EXISTS consolidation_cursor (
            scope_kind TEXT NOT NULL, scope_namespace TEXT NOT NULL, scope_subject TEXT NOT NULL,
            last_id TEXT NOT NULL, PRIMARY KEY(scope_kind,scope_namespace,scope_subject)) STRICT;",
        )?;
        let cursor: Option<String> = tx.query_row(
            "SELECT last_id FROM consolidation_cursor WHERE scope_kind=?1 AND scope_namespace=?2 AND scope_subject=?3",
            params![kind, namespace, subject], |row| row.get(0)).optional()?;
        let ids = tx.prepare("SELECT id FROM entries WHERE scope_kind=?1 AND scope_namespace=?2 AND scope_subject=?3 AND id > ?4 ORDER BY id LIMIT ?5")?
            .query_map(params![kind, namespace, subject, cursor.as_deref().unwrap_or_default(), PAGE as i64], |row| row.get::<_,String>(0))?
            .collect::<Result<Vec<_>,_>>()?;
        let mut retired = 0;
        for id in &ids {
            if cancelled() {
                return Ok(0);
            }
            if retire_duplicate(&tx, scope, id)? {
                retired += 1;
            }
        }
        if ids.len() == PAGE {
            tx.execute("INSERT OR REPLACE INTO consolidation_cursor (scope_kind,scope_namespace,scope_subject,last_id) VALUES (?1,?2,?3,?4)", params![kind,namespace,subject,ids.last()])?;
        } else if cursor.is_some() {
            tx.execute("DELETE FROM consolidation_cursor WHERE scope_kind=?1 AND scope_namespace=?2 AND scope_subject=?3",params![kind,namespace,subject])?;
        }
        if cancelled() {
            return Ok(0);
        }
        tx.commit()?;
        Ok(retired)
    }
}

fn retire_duplicate(tx: &Connection, scope: &MemoryScope, id: &str) -> Result<bool, MemoryError> {
    let (kind, namespace, subject) = scope_key(scope);
    let text: Option<String> = tx.query_row("SELECT e.text FROM entries e JOIN automatic_topics a USING(scope_kind,scope_namespace,scope_subject,id)
        WHERE e.scope_kind=?1 AND e.scope_namespace=?2 AND e.scope_subject=?3 AND e.id=?4
        AND e.source='hypothesis' AND a.newest_at IS NOT NULL AND length(CAST(e.text AS BLOB)) <= 512",
        params![kind,namespace,subject,id], |row| row.get(0)).optional()?;
    let Some(text) = text else {
        return Ok(false);
    };
    let stem = text.strip_suffix('.').unwrap_or(&text);
    if stem.is_empty() || stem.ends_with('.') || stem.trim() != stem {
        return Ok(false);
    }
    let variant = if stem == text {
        format!("{stem}.")
    } else {
        stem.to_owned()
    };
    let keep: Option<String> = tx.query_row("SELECT id FROM entries WHERE scope_kind=?1 AND scope_namespace=?2 AND scope_subject=?3 AND text=?4",
        params![kind, namespace, subject, variant], |row| row.get(0)).optional()?;
    let Some(keep) = keep else {
        return Ok(false);
    };
    let retire = MemoryId::new(id.to_owned())?;
    let Some(pair) = read_pair(tx, scope, &MemoryId::new(keep)?, &retire)? else {
        return Ok(false);
    };
    let preferred = &pair.retained;
    let old = &pair.redundant;
    if preferred.provenance.source == MemorySource::Hypothesis
        && preferred.provenance.recorded_at_unix_ms <= old.provenance.recorded_at_unix_ms
    {
        return Ok(false);
    }
    delete_entry(tx, scope, &retire)
}
