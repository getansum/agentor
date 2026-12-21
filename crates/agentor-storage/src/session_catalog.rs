use rusqlite::{OptionalExtension, TransactionBehavior, params};

use crate::{SessionId, SessionPayload, SessionStore, StorageError};

const UNTITLED: &str = "Untitled";

fn displayed_title(title: String) -> String {
    if title.trim().is_empty() {
        UNTITLED.into()
    } else {
        title
    }
}

/// Lightweight workspace index. Settings are opaque to the snapshot store.
#[derive(Clone, Debug)]
pub struct SessionEntry {
    pub number: i64,
    pub id: SessionId,
    pub title: String,
    pub settings: String,
    pub active: bool,
    pub last_active: Option<i64>,
    revision: i64,
    original_title: String,
}

impl SessionStore {
    // Only legacy placeholder names are safe to adopt. Never repopulate this
    // table on reopen: even renaming to the same placeholder pins the name.
    fn init_titles(tx: &rusqlite::Transaction<'_>) -> Result<(), StorageError> {
        // Query sqlite_schema in the transaction: a connection opened before
        // another writer installed this extension can have stale schema metadata.
        let exists: bool = tx.query_row(
            "SELECT EXISTS (SELECT 1 FROM main.sqlite_schema WHERE type='table' AND name='automatic_titles')",
            [],
            |row| row.get(0),
        )?;
        if !exists {
            tx.execute_batch(
                "CREATE TABLE automatic_titles (number INTEGER PRIMARY KEY) STRICT;
                INSERT INTO automatic_titles SELECT number FROM session_catalog
                    WHERE title IN ('Default','Untitled');
                CREATE TRIGGER delete_automatic_title AFTER DELETE ON session_catalog
                BEGIN DELETE FROM automatic_titles WHERE number=OLD.number; END;",
            )?;
        }
        Ok(())
    }

    /// A suggestion changes only display metadata, never settings or focus.
    /// Blank suggestions are ignored; manual names are never overwritten.
    pub fn suggest_title(&self, id: &SessionId, title: &str) -> Result<bool, StorageError> {
        let title = title.trim();
        if title.is_empty() {
            return Ok(false);
        }
        Ok(self.connection.execute(
            "UPDATE session_catalog SET title=?2 WHERE id=?1 AND title<>?2
            AND number IN (SELECT number FROM automatic_titles)",
            params![id.as_str(), title],
        )? == 1)
    }

    /// Optional extension for editable input. Older catalogs acquire it on
    /// first use. Queue writes must not change the conversation revision.
    pub fn pending_input(&self, id: &SessionId) -> Result<Option<Vec<u8>>, StorageError> {
        self.connection.execute_batch(
            "CREATE TABLE IF NOT EXISTS session_input (
            id TEXT PRIMARY KEY NOT NULL, payload BLOB NOT NULL) STRICT;
            CREATE TRIGGER IF NOT EXISTS delete_session_input AFTER DELETE ON session_catalog
            BEGIN DELETE FROM session_input WHERE id=OLD.id; END;",
        )?;
        Ok(self
            .connection
            .query_row(
                "SELECT payload FROM session_input WHERE id=?",
                [id.as_str()],
                |row| row.get(0),
            )
            .optional()?)
    }

    /// Compare-and-swap prevents a stale console overwriting another's queue.
    pub fn replace_pending_input(
        &self,
        id: &SessionId,
        prior: Option<&[u8]>,
        next: &[u8],
    ) -> Result<bool, StorageError> {
        Ok(self.connection.execute("INSERT INTO session_input(id,payload)
            SELECT id,?2 FROM session_catalog WHERE id=?1 AND ?3 IS (SELECT payload FROM session_input WHERE id=?1)
            ON CONFLICT(id) DO UPDATE SET payload=excluded.payload", params![id.as_str(), next, prior])? == 1)
    }

    /// Desktop follow-ups have their own payload so older clients can update
    /// `session_input` without dropping messages they do not understand.
    pub fn init_desktop_queue(&self) -> Result<(), StorageError> {
        self.connection.execute_batch(
            "CREATE TABLE IF NOT EXISTS desktop_queue (
             id TEXT PRIMARY KEY NOT NULL, payload BLOB NOT NULL) STRICT;
             CREATE TRIGGER IF NOT EXISTS delete_desktop_queue AFTER DELETE ON session_catalog
             BEGIN DELETE FROM desktop_queue WHERE id=OLD.id; END;",
        )?;
        Ok(())
    }

    pub fn desktop_queue(&self, id: &SessionId) -> Result<Option<Vec<u8>>, StorageError> {
        Ok(self
            .connection
            .query_row(
                "SELECT payload FROM desktop_queue WHERE id=?",
                [id.as_str()],
                |row| row.get(0),
            )
            .optional()?)
    }

    /// Claim and edit operations use CAS; a stale client cannot submit or
    /// modify an already changed row, or resurrect a deleted session.
    pub fn replace_desktop_queue(
        &self,
        id: &SessionId,
        prior: Option<&[u8]>,
        next: &[u8],
    ) -> Result<bool, StorageError> {
        Ok(self.connection.execute("INSERT INTO desktop_queue(id,payload)
            SELECT id,?2 FROM session_catalog WHERE id=?1 AND ?3 IS (SELECT payload FROM desktop_queue WHERE id=?1)
            ON CONFLICT(id) DO UPDATE SET payload=excluded.payload", params![id.as_str(), next, prior])? == 1)
    }

    /// A change stamp comparable only on this open store. External commits
    /// change SQLite's data version; writes on this connection change its
    /// total change count. Unrelated writes can also invalidate the stamp.
    pub fn catalog_stamp(&self) -> Result<(i64, u64), StorageError> {
        let external = self
            .connection
            .query_row("PRAGMA data_version", [], |row| row.get(0))?;
        Ok((external, self.connection.total_changes()))
    }

    pub fn catalog(&self, workspace: &str) -> Result<Vec<SessionEntry>, StorageError> {
        read_catalog(&self.connection, workspace)
    }
}

pub(super) fn read_catalog(
    connection: &rusqlite::Connection,
    workspace: &str,
) -> Result<Vec<SessionEntry>, StorageError> {
    let mut query = connection.prepare(
        "SELECT number, id, title, settings, active, revision, last_active
         FROM session_catalog WHERE workspace=? ORDER BY number",
    )?;
    let mut rows = query.query([workspace])?;
    let mut entries = Vec::new();
    while let Some(row) = rows.next()? {
        // Older versions could write a blank title. Display a safe fallback
        // without changing the row or its automatic/manual status.
        let title = displayed_title(row.get(2)?);
        entries.push(SessionEntry {
            number: row.get(0)?,
            id: SessionId::new(row.get::<_, String>(1)?)?,
            original_title: title.clone(),
            title,
            settings: row.get(3)?,
            active: row.get(4)?,
            revision: row.get(5)?,
            last_active: row.get(6)?,
        });
    }
    Ok(entries)
}

impl SessionStore {
    /// Register an explicit key or atomically select the first default for this workspace.
    pub fn register_session(
        &mut self,
        workspace: &str,
        explicit: Option<&SessionId>,
    ) -> Result<SessionEntry, StorageError> {
        let tx = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        Self::init_titles(&tx)?;
        if let Some(id) = explicit {
            let title = displayed_title(id.as_str().to_owned());
            let inserted = tx.execute(
                "INSERT OR IGNORE INTO session_catalog(workspace,id,title) VALUES (?1,?2,?3)",
                params![workspace, id.as_str(), title],
            )?;
            if inserted == 1 {
                tx.execute(
                    "INSERT INTO automatic_titles VALUES (?)",
                    [tx.last_insert_rowid()],
                )?;
            }
        } else {
            let inserted = tx.execute(
                "INSERT INTO session_catalog(workspace,id,title,active,last_active)
                 SELECT ?1, lower(hex(randomblob(16))), 'Default', 1, unixepoch()
                WHERE NOT EXISTS(SELECT 1 FROM session_catalog WHERE workspace=?1 AND active=1)",
                [workspace],
            )?;
            if inserted == 1 {
                tx.execute(
                    "INSERT INTO automatic_titles VALUES (?)",
                    [tx.last_insert_rowid()],
                )?;
            }
        }
        tx.commit()?;
        self.catalog(workspace)?
            .into_iter()
            .find(|entry| explicit.map_or(entry.active, |id| entry.id == *id))
            .ok_or(StorageError::SessionUnavailable)
    }

    /// Fork copies only the durable checkpoint, never process state or files.
    pub fn create_session(
        &mut self,
        workspace: &str,
        title: &str,
        fork: Option<&SessionId>,
    ) -> Result<SessionEntry, StorageError> {
        self.create_session_checked(workspace, title, fork, |_| Ok(()))
    }

    /// Validates the exact payload to be copied while holding the writer transaction.
    pub fn create_session_checked(
        &mut self,
        workspace: &str,
        title: &str,
        fork: Option<&SessionId>,
        validate: impl FnOnce(&SessionPayload) -> Result<(), StorageError>,
    ) -> Result<SessionEntry, StorageError> {
        self.create_session_with_history(workspace, title, fork, |payload| {
            if let Some(data) = &payload {
                validate(data)?;
            }
            Ok(payload)
        })
    }

    /// Transform a source snapshot inside the transaction that creates the branch.
    pub fn create_session_with_history(
        &mut self,
        workspace: &str,
        title: &str,
        fork: Option<&SessionId>,
        transform: impl FnOnce(Option<SessionPayload>) -> Result<Option<SessionPayload>, StorageError>,
    ) -> Result<SessionEntry, StorageError> {
        let title = title.trim();
        let tx = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        Self::init_titles(&tx)?;
        let number: i64 = tx.query_row(
            "INSERT INTO session_catalog(workspace,id,title)
             VALUES (?,lower(hex(randomblob(16))),?) RETURNING number",
            params![workspace, if title.is_empty() { UNTITLED } else { title }],
            |row| row.get(0),
        )?;
        if title.is_empty() {
            tx.execute("INSERT INTO automatic_titles VALUES (?)", [number])?;
        }
        if let Some(source) = fork {
            let valid: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM session_catalog WHERE workspace=? AND id=?)",
                params![workspace, source.as_str()],
                |row| row.get(0),
            )?;
            if !valid {
                return Err(StorageError::SessionUnavailable);
            }
            let payload = tx
                .query_row(
                    "SELECT payload_version,payload FROM sessions WHERE id=?",
                    [source.as_str()],
                    |row| {
                        Ok(SessionPayload {
                            version: row.get(0)?,
                            bytes: row.get(1)?,
                        })
                    },
                )
                .optional()?;
            if let Some(payload) = transform(payload)? {
                tx.execute("INSERT INTO sessions (id, payload_version, payload) SELECT id,?,? FROM session_catalog WHERE number=?", params![payload.version,payload.bytes,number])?;
            }
        }
        tx.commit()?;
        self.catalog(workspace)?
            .into_iter()
            .find(|entry| entry.number == number)
            .ok_or(StorageError::SessionUnavailable)
    }

    /// Optimistic metadata update. Changing a setting does not steal focus from another CLI.
    pub fn update_session(
        &mut self,
        workspace: &str,
        entry: &mut SessionEntry,
        select: bool,
    ) -> Result<(), StorageError> {
        self.update_entry(
            workspace,
            entry,
            select,
            None,
            entry.title != entry.original_title,
        )
    }

    /// Explicit rename pins even an unchanged name.
    pub fn rename_session(
        &mut self,
        workspace: &str,
        entry: &mut SessionEntry,
    ) -> Result<(), StorageError> {
        self.update_entry(workspace, entry, false, None, true)
    }

    /// Commit model selection and optional adapted history against the same snapshot.
    /// A concurrent turn or catalog change invalidates the entire switch.
    pub fn switch_model(
        &mut self,
        workspace: &str,
        entry: &mut SessionEntry,
        expected: Option<&SessionPayload>,
        replacement: Option<&SessionPayload>,
    ) -> Result<(), StorageError> {
        self.update_entry(
            workspace,
            entry,
            false,
            Some((expected, replacement)),
            false,
        )
    }

    fn update_entry(
        &mut self,
        workspace: &str,
        entry: &mut SessionEntry,
        select: bool,
        snapshot: Option<(Option<&SessionPayload>, Option<&SessionPayload>)>,
        rename: bool,
    ) -> Result<(), StorageError> {
        let title = if rename {
            let title = entry.title.trim();
            if title.is_empty() {
                return Err(StorageError::BlankSessionTitle);
            }
            Some(title)
        } else {
            None
        };
        let tx = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        if let Some((expected, replacement)) = snapshot {
            let valid = match (expected, replacement) {
                (Some(old), Some(new)) => {
                    crate::sqlite::replace_snapshot(&tx, &entry.id, old, new)? == 1
                }
                (_, None) => crate::sqlite::load_snapshot(&tx, &entry.id)?.as_ref() == expected,
                (None, Some(_)) => false,
            };
            if !valid {
                return Err(StorageError::SessionUnavailable);
            }
        }
        if select || rename {
            Self::init_titles(&tx)?;
        }
        if select {
            tx.execute(
                "UPDATE session_catalog SET active=0 WHERE workspace=? AND active=1",
                [workspace],
            )?;
        }
        if rename {
            tx.execute(
                "DELETE FROM automatic_titles WHERE number=?",
                [entry.number],
            )?;
        }
        let title: String = tx
            .query_row(
                "UPDATE session_catalog SET title=coalesce(?1,title), settings=?2,
             active=CASE WHEN ?3 THEN 1 ELSE active END, revision=revision+1,
             last_active=CASE WHEN ?3 THEN unixepoch() ELSE last_active END
             WHERE workspace=?4 AND number=?5 AND id=?6 AND revision=?7 RETURNING title",
                params![
                    title,
                    entry.settings,
                    select,
                    workspace,
                    entry.number,
                    entry.id.as_str(),
                    entry.revision
                ],
                |row| row.get(0),
            )
            .optional()?
            .ok_or(StorageError::SessionUnavailable)?;
        tx.commit()?;
        let title = displayed_title(title);
        entry.original_title.clone_from(&title);
        entry.title = title;
        entry.revision += 1;
        entry.active |= select;
        Ok(())
    }

    pub fn delete_session(&mut self, workspace: &str, number: i64) -> Result<(), StorageError> {
        let tx = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let id: Option<String> = tx.query_row(
            "DELETE FROM session_catalog WHERE workspace=? AND number=? AND active=0 RETURNING id",
            params![workspace,number], |row|row.get(0),
        ).optional()?;
        let id = id.ok_or(StorageError::SessionUnavailable)?;
        tx.execute("DELETE FROM sessions WHERE id=?", [&id])?;
        tx.execute("DELETE FROM session_teams WHERE session_id=?", [&id])?;
        tx.execute(
            "DELETE FROM sessions WHERE id IN (SELECT id FROM session_workers WHERE owner=?)",
            [&id],
        )?;
        // Keep the journal IDs reserved so a worker in another client cannot
        // commit its first checkpoint after the owner has been deleted.
        tx.execute("UPDATE session_workers SET deleted=1 WHERE owner=?", [&id])?;
        tx.commit()?;
        Ok(())
    }
}
