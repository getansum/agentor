use super::*;

const SCHEMA: &str = include_str!("session_dialogue.sql");
const MAX_PAGE_SIZE: usize = 512;

/// Exclusive continuation position in a specific saved dialogue generation.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DialogueCursor {
    id: SessionId,
    generation: [u8; 16],
    before: usize,
}

#[derive(Clone, Copy, Debug)]
pub enum DialoguePageStart<'a> {
    Latest,
    Before(usize),
    Older(&'a DialogueCursor),
}

#[derive(Debug)]
pub struct DialoguePage {
    pub rows: Vec<Vec<u8>>,
    pub older: Option<DialogueCursor>,
    pub total: usize,
}

/// The interpretation of the payload belongs to the runtime, not SQLite.
pub struct DialogueProjection {
    pub rows: Vec<Vec<u8>>,
    /// `None` leaves preview classification unknown for a dialogue-only projector.
    pub preview_eligible: Option<bool>,
}

struct PageRequest<'a> {
    workspace: &'a str,
    number: i64,
    binding: &'a [u8],
    start: DialoguePageStart<'a>,
    limit: usize,
    preview: bool,
}

impl SessionStore {
    /// Returns chronological opaque rows for a workspace catalog entry. Only a
    /// fresh read on a cache miss loads the canonical snapshot and calls `project`.
    /// The projection must validate `binding` against the snapshot. A request
    /// returns 1–512 rows (when available), without truncating the stored dialogue.
    pub fn dialogue_page<E: From<StorageError>>(
        &self,
        workspace: &str,
        number: i64,
        binding: &[u8],
        start: DialoguePageStart<'_>,
        limit: usize,
        project: impl FnOnce(&SessionPayload) -> Result<Vec<Vec<u8>>, E>,
    ) -> Result<DialoguePage, E> {
        self.projected_dialogue_page(workspace, number, binding, start, limit, |payload| {
            Ok(DialogueProjection {
                rows: project(payload)?,
                preview_eligible: None,
            })
        })
    }

    /// Like `dialogue_page`, with a generation-bound preview classification.
    pub fn projected_dialogue_page<E: From<StorageError>>(
        &self,
        workspace: &str,
        number: i64,
        binding: &[u8],
        start: DialoguePageStart<'_>,
        limit: usize,
        project: impl FnOnce(&SessionPayload) -> Result<DialogueProjection, E>,
    ) -> Result<DialoguePage, E> {
        let request = PageRequest {
            workspace,
            number,
            binding,
            start,
            limit,
            preview: false,
        };
        Ok(self
            .read_dialogue(request, |_, _| Ok(true), project)?
            .unwrap_or(DialoguePage {
                rows: Vec::new(),
                older: None,
                total: 0,
            }))
    }

    /// Reads the newest page only if the saved generation and independently
    /// persisted queue / attempts permit preview. The guard runs against the
    /// same SQLite transaction as the page read.
    pub fn preview_dialogue_page<E: From<StorageError>>(
        &self,
        workspace: &str,
        number: i64,
        binding: &[u8],
        limit: usize,
        idle: impl Fn(Option<Vec<u8>>, Vec<ExternalActionRecord>) -> Result<bool, E>,
        project: impl FnOnce(&SessionPayload) -> Result<DialogueProjection, E>,
    ) -> Result<Option<DialoguePage>, E> {
        let request = PageRequest {
            workspace,
            number,
            binding,
            start: DialoguePageStart::Latest,
            limit,
            preview: true,
        };
        self.read_dialogue(request, idle, project)
    }

    fn read_dialogue<E: From<StorageError>>(
        &self,
        request: PageRequest<'_>,
        idle: impl Fn(Option<Vec<u8>>, Vec<ExternalActionRecord>) -> Result<bool, E>,
        project: impl FnOnce(&SessionPayload) -> Result<DialogueProjection, E>,
    ) -> Result<Option<DialoguePage>, E> {
        let PageRequest {
            workspace,
            number,
            binding,
            start,
            limit,
            preview,
        } = request;
        let limit = limit.clamp(1, MAX_PAGE_SIZE);
        // The outer option reports a cache miss; the inner option reports
        // whether the current snapshot and side records allow preview.
        let lookup =
            |tx: &Transaction<'_>, id: &SessionId| -> Result<Option<Option<DialoguePage>>, E> {
                let meta = cached_metadata(tx, id, binding, preview)?;
                if preview {
                    if let Some((_, _, Some(false))) = meta {
                        return Ok(Some(None));
                    }
                    if !idle(
                        pending_input(tx, id)?,
                        external_actions::read_actions(tx, id, binding)?,
                    )? {
                        return Ok(Some(None));
                    }
                    if !matches!(meta, Some((_, _, Some(true)))) {
                        return Ok(None);
                    }
                }
                Ok(meta
                    .map(|(generation, total, _)| {
                        read_page(tx, id.clone(), generation, total, start, limit).map(Some)
                    })
                    .transpose()?)
            };
        // On a miss retry under a writer lock so projection cannot race a save.
        {
            let tx = self
                .connection
                .unchecked_transaction()
                .map_err(StorageError::from)?;
            let id = catalog_id_for_page(&tx, workspace, number, start)?;
            if let Some(page) = lookup(&tx, &id)? {
                return Ok(page);
            }
        }
        if matches!(start, DialoguePageStart::Older(_)) {
            return Err(StorageError::StaleDialogueCursor.into());
        }
        let tx = Transaction::new_unchecked(&self.connection, TransactionBehavior::Immediate)
            .map_err(StorageError::from)?;
        tx.execute_batch(SCHEMA).map_err(StorageError::from)?;
        let id = catalog_id_for_page(&tx, workspace, number, start)?;
        if let Some(page) = lookup(&tx, &id)? {
            tx.commit().map_err(StorageError::from)?;
            return Ok(page);
        }
        let page = if let Some(payload) = load_snapshot(&tx, &id).map_err(StorageError::from)? {
            let projection = project(&payload)?;
            let generation = cache_projection(&tx, &id, binding, &projection)?;
            if !preview || projection.preview_eligible == Some(true) {
                Some(read_page(
                    &tx,
                    id,
                    generation,
                    projection.rows.len(),
                    start,
                    limit,
                )?)
            } else {
                None
            }
        } else {
            None
        };
        tx.commit().map_err(StorageError::from)?;
        Ok(page)
    }
}

fn has_table(tx: &Transaction<'_>, name: &str) -> Result<bool, StorageError> {
    Ok(tx.query_row(
        "SELECT EXISTS (SELECT 1 FROM sqlite_schema WHERE type='table' AND name=?)",
        [name],
        |row| row.get(0),
    )?)
}

fn pending_input(tx: &Transaction<'_>, id: &SessionId) -> Result<Option<Vec<u8>>, StorageError> {
    if !has_table(tx, "session_input")? {
        return Ok(None);
    }
    Ok(tx
        .query_row(
            "SELECT payload FROM session_input WHERE id=?",
            [id.as_str()],
            |row| row.get(0),
        )
        .optional()?)
}

fn catalog_id_for_page(
    tx: &Transaction<'_>,
    workspace: &str,
    number: i64,
    start: DialoguePageStart<'_>,
) -> Result<SessionId, StorageError> {
    let id = tx
        .query_row(
            "SELECT id FROM session_catalog WHERE workspace=? AND number=?
         AND NOT EXISTS (SELECT 1 FROM session_workers WHERE id=session_catalog.id)",
            params![workspace, number],
            |row| row.get::<_, String>(0),
        )
        .optional()?
        .ok_or(match start {
            DialoguePageStart::Older(_) => StorageError::StaleDialogueCursor,
            _ => StorageError::SessionUnavailable,
        })?;
    SessionId::new(id)
}

type CachedDialogue = ([u8; 16], usize, Option<bool>);

fn cached_metadata(
    tx: &Transaction<'_>,
    id: &SessionId,
    binding: &[u8],
    preview: bool,
) -> Result<Option<CachedDialogue>, StorageError> {
    let sql = if preview {
        if !has_table(tx, "session_dialogue_preview_v1")? {
            return Ok(None);
        }
        "SELECT d.generation, d.total, p.eligible FROM session_dialogue_v1 AS d
         LEFT JOIN session_dialogue_preview_v1 AS p
         ON p.session_id=d.session_id AND p.generation=d.generation
         WHERE d.session_id=? AND d.binding=?"
    } else {
        if !has_table(tx, "session_dialogue_v1")? {
            return Ok(None);
        }
        "SELECT generation, total, NULL FROM session_dialogue_v1 WHERE session_id=? AND binding=?"
    };
    let meta = tx
        .query_row(sql, params![id.as_str(), binding], |row| {
            Ok((row.get(0)?, row.get::<_, isize>(1)?, row.get(2)?))
        })
        .optional()?;
    meta.map(|(generation, total, eligible)| {
        let total =
            usize::try_from(total).map_err(|_| StorageError::IncompleteDialogueProjection)?;
        Ok((generation, total, eligible))
    })
    .transpose()
}

fn cache_projection(
    tx: &Transaction<'_>,
    id: &SessionId,
    binding: &[u8],
    projection: &DialogueProjection,
) -> Result<[u8; 16], StorageError> {
    let rows = &projection.rows;
    tx.execute(
        "DELETE FROM session_dialogue_rows_v1 WHERE session_id=?",
        [id.as_str()],
    )?;
    {
        let mut insert = tx.prepare(
            "INSERT INTO session_dialogue_rows_v1 (session_id, ordinal, content) VALUES (?,?,?)",
        )?;
        for (ordinal, bytes) in rows.iter().enumerate() {
            insert.execute(params![id.as_str(), ordinal as isize, bytes])?;
        }
    }
    let generation: [u8; 16] = tx.query_row(
        "INSERT INTO session_dialogue_v1 (session_id, binding, generation, total)
         VALUES (?, ?, randomblob(16), ?) ON CONFLICT(session_id) DO UPDATE SET
         binding=excluded.binding, generation=excluded.generation, total=excluded.total
         RETURNING generation",
        params![id.as_str(), binding, rows.len() as isize],
        |row| row.get(0),
    )?;
    if let Some(eligible) = projection.preview_eligible {
        tx.execute(
            "INSERT INTO session_dialogue_preview_v1 (session_id, generation, eligible)
             VALUES (?, ?, ?) ON CONFLICT(session_id) DO UPDATE SET
             generation=excluded.generation, eligible=excluded.eligible",
            params![id.as_str(), generation, eligible],
        )?;
    }
    Ok(generation)
}

const PAGE_SQL: &str = "SELECT content FROM session_dialogue_rows_v1
    WHERE session_id=? AND ordinal<? ORDER BY ordinal DESC LIMIT ?";

fn read_page(
    tx: &Transaction<'_>,
    id: SessionId,
    generation: [u8; 16],
    total: usize,
    start: DialoguePageStart<'_>,
    limit: usize,
) -> Result<DialoguePage, StorageError> {
    let before = match start {
        DialoguePageStart::Latest => total,
        DialoguePageStart::Before(ordinal) => ordinal.min(total),
        DialoguePageStart::Older(cursor) if cursor.id == id && cursor.generation == generation => {
            cursor.before
        }
        DialoguePageStart::Older(_) => return Err(StorageError::StaleDialogueCursor),
    };
    let mut statement = tx.prepare(PAGE_SQL)?;
    let mut rows = statement
        .query_map(
            params![id.as_str(), before as isize, limit as isize],
            |row| row.get(0),
        )?
        .collect::<rusqlite::Result<Vec<Vec<u8>>>>()?;
    if rows.len() != before.min(limit) {
        return Err(StorageError::IncompleteDialogueProjection);
    }
    rows.reverse();
    let next = before - rows.len();
    Ok(DialoguePage {
        rows,
        older: (next > 0).then_some(DialogueCursor {
            id,
            generation,
            before: next,
        }),
        total,
    })
}
