//! Local diagnostics database. Public reports never need to read the key or blobs.
mod content;
pub mod inspection;
#[cfg(test)]
mod tests;

use crate::Record;
use content::Key;
use rusqlite::{Connection, ErrorCode, OpenFlags, TransactionBehavior, params};
use serde_json::{Value, json};
use std::{fs, io, path::Path};

const DB: &str = "diagnostics.sqlite3";
const RETAIN: i64 = 20;
/// Pages reclaimed per `incremental_vacuum` step, so a large database does not
/// hold the write lock for the whole shrink on one open.
const VACUUM_PAGES: i64 = 4096;

pub(crate) struct Store {
    db: Connection,
    run: i64,
    key: Option<Key>,
    /// Set by `fail_next_append`; consumed by the next `append`.
    #[cfg(test)]
    fail_next: bool,
}

/// Why a batch could not be stored.
#[derive(Debug)]
pub(crate) enum AppendError {
    /// Any database failure; later batches may succeed again.
    Io(io::Error),
    /// The run row was deleted by retention or `clear`. Nothing more can be
    /// written for this process, so the writer must stop instead of failing
    /// on every batch.
    RunRemoved,
}

impl From<io::Error> for AppendError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

/// Lets callers that only report `io::Error` propagate a failed write.
impl From<AppendError> for io::Error {
    fn from(error: AppendError) -> Self {
        match error {
            AppendError::Io(error) => error,
            AppendError::RunRemoved => {
                Self::new(io::ErrorKind::NotFound, "diagnostics run was removed")
            }
        }
    }
}

/// A foreign key violation on insert can only mean the own `runs` row is gone:
/// events and blobs reference exactly that row and are the only inserts.
fn run_removed(error: &rusqlite::ffi::Error) -> bool {
    error.code == ErrorCode::ConstraintViolation
        && error.extended_code.get() == rusqlite::ffi::SQLITE_CONSTRAINT_FOREIGNKEY
}

impl Store {
    pub(crate) fn open(dir: &Path, run: i64, full: bool) -> io::Result<Self> {
        let mut builder = fs::DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        builder.recursive(true).create(dir)?;
        if !dir.symlink_metadata()?.is_dir() {
            return Err(io::Error::other("invalid diagnostics directory"));
        }
        let mut db = Connection::open_with_flags(
            dir.canonicalize()?.join(DB),
            OpenFlags::SQLITE_OPEN_READ_WRITE
                | OpenFlags::SQLITE_OPEN_CREATE
                | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )
        .map_err(io::Error::other)?;
        db.execute_batch("PRAGMA foreign_keys=ON; PRAGMA secure_delete=ON;")
            .map_err(io::Error::other)?;
        // Only a database without tables can switch to auto_vacuum; on an existing
        // file the pragma is a no-op and the old layout is kept.
        let fresh: bool = db
            .query_row(
                "SELECT NOT EXISTS(SELECT 1 FROM sqlite_schema WHERE name='runs')",
                [],
                |r| r.get(0),
            )
            .map_err(io::Error::other)?;
        if fresh {
            db.execute_batch("PRAGMA auto_vacuum = FULL;")
                .map_err(io::Error::other)?;
        }
        let tx = db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(io::Error::other)?;
        tx.execute_batch("
            CREATE TABLE IF NOT EXISTS runs(seq INTEGER PRIMARY KEY, run INTEGER UNIQUE NOT NULL);
            CREATE TABLE IF NOT EXISTS blobs(
                run INTEGER REFERENCES runs(run) ON DELETE CASCADE,
                id BLOB, data BLOB NOT NULL, PRIMARY KEY(run,id)
            );
            CREATE TABLE IF NOT EXISTS events(
                seq INTEGER PRIMARY KEY, run INTEGER REFERENCES runs(run) ON DELETE CASCADE,
                elapsed_us INTEGER, operation INTEGER, parent INTEGER, name TEXT, fields TEXT, blob_id BLOB
            );
            CREATE INDEX IF NOT EXISTS event_order ON events(run,seq);
        ").map_err(io::Error::other)?;
        tx.execute("INSERT INTO runs(run) VALUES(?)", [run])
            .map_err(io::Error::other)?;
        // A run without recording_closed may still be written by another live
        // process; short CLI commands must never evict it. Keep the newest RETAIN
        // closed runs and drop only older closed ones.
        let removed = tx
            .execute(
                "WITH closed AS (
                     SELECT seq FROM runs r
                     WHERE EXISTS(SELECT 1 FROM events e WHERE e.run=r.run AND e.name='recording_closed'))
                 DELETE FROM runs WHERE seq IN (
                     SELECT seq FROM closed ORDER BY seq DESC LIMIT -1 OFFSET ?)",
                [RETAIN],
            )
            .map_err(io::Error::other)?;
        let key = if full {
            let empty: bool = tx
                .query_row("SELECT NOT EXISTS(SELECT 1 FROM blobs)", [], |r| r.get(0))
                .map_err(io::Error::other)?;
            Some(Key::load(dir, empty)?)
        } else {
            None
        };
        tx.commit().map_err(io::Error::other)?;
        if removed > 0 {
            // Frees pages back to the file in auto_vacuum databases; harmless no-op
            // on legacy files. Runs outside the open transaction to keep it short.
            let _ = db.execute_batch(&format!("PRAGMA incremental_vacuum({VACUUM_PAGES});"));
        }
        Ok(Self {
            db,
            run,
            key,
            #[cfg(test)]
            fail_next: false,
        })
    }

    pub(crate) fn append(&mut self, batch: &[Record]) -> Result<(), AppendError> {
        #[cfg(test)]
        if std::mem::take(&mut self.fail_next) {
            return Err(AppendError::Io(io::Error::other(
                rusqlite::Error::SqliteFailure(
                    rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_FULL),
                    None,
                ),
            )));
        }
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(io::Error::other)?;
        // Every `?` here drops `tx`, which rolls the partial batch back.
        {
            let mut event = tx.prepare(
                "INSERT INTO events(run,elapsed_us,operation,parent,name,fields,blob_id)
                     VALUES(?,?,?,?,?,?,?)",
            )?;
            let mut exists =
                tx.prepare("SELECT EXISTS(SELECT 1 FROM blobs WHERE run=? AND id=?)")?;
            let mut put = tx.prepare("INSERT INTO blobs(run,id,data) VALUES(?,?,?)")?;
            for record in batch {
                let id = if let (Some(key), Some(bytes)) = (&self.key, &record.content) {
                    let id = key.id(self.run, bytes);
                    let found: bool =
                        exists.query_row(params![self.run, id.as_ref()], |r| r.get(0))?;
                    if !found {
                        let data = key.seal(id.as_ref(), bytes)?;
                        put.execute(params![self.run, id.as_ref(), data])?;
                    }
                    Some(id)
                } else {
                    None
                };
                event.execute(params![
                    self.run,
                    record.elapsed_us as i64,
                    record.operation,
                    record.parent,
                    record.name,
                    record.fields.to_string(),
                    id.as_ref().map(|tag| tag.as_ref())
                ])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// Test hook: the next `append` fails with a plain database error, as if the
    /// disk were full; the batch is counted as lost and later appends succeed.
    #[cfg(test)]
    pub(crate) fn fail_next_append(&mut self) {
        self.fail_next = true;
    }

    /// Test hook: simulate another process pruning or clearing this run.
    #[cfg(test)]
    pub(crate) fn forget_run(&mut self, run: i64) {
        self.db
            .execute("DELETE FROM runs WHERE run = ?", [run])
            .map_err(io::Error::other)
            .unwrap_or_else(|error| panic!("cannot remove run: {error}"));
    }
}

impl From<rusqlite::Error> for AppendError {
    fn from(error: rusqlite::Error) -> Self {
        if let rusqlite::Error::SqliteFailure(failure, _) = &error
            && run_removed(failure)
        {
            Self::RunRemoved
        } else {
            Self::Io(io::Error::other(error))
        }
    }
}

fn reader(dir: &Path) -> io::Result<Option<Connection>> {
    if !dir.join(DB).try_exists()? {
        return Ok(None);
    }
    Connection::open_with_flags(
        dir.canonicalize()?.join(DB),
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )
    .map(Some)
    .map_err(io::Error::other)
}

fn read_content(
    db: &Connection,
    dir: &Path,
    key: &mut Option<Key>,
    run: i64,
    seq: i64,
) -> io::Result<Vec<u8>> {
    let (id, data): (Vec<u8>, Vec<u8>) = db
        .query_row(
            "SELECT b.id, b.data FROM events e JOIN blobs b ON b.run=e.run AND b.id=e.blob_id
         WHERE e.run=? AND e.seq=?",
            params![run, seq],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .map_err(io::Error::other)?;
    let key = match key {
        Some(k) => k,
        None => key.insert(Key::load(dir, false)?),
    };
    key.open(&id, data)
}

/// Return events from the latest run. Only explicitly requested local reports
/// contain payloads (UTF-8 strings or byte arrays for binary data).
pub fn report(dir: &Path, include_content: bool) -> io::Result<Value> {
    let Some(db) = reader(dir)? else {
        return Ok(json!({"events":[]}));
    };
    let mut query = db.prepare(inspection::EVENTS).map_err(io::Error::other)?;
    let mut rows = query.query([None::<i64>]).map_err(io::Error::other)?;
    let mut events = Vec::new();
    let mut key = None;
    while let Some(row) = rows.next().map_err(io::Error::other)? {
        let entry = inspection::entry(row)?;
        let mut event = json!({
            "elapsed_us": entry.elapsed_us,
            "operation": entry.operation,
            "parent": entry.parent,
            "name": entry.name,
            "fields": entry.fields,
        });
        if include_content && entry.has_content {
            let run = row.get("run").map_err(io::Error::other)?;
            let data = read_content(&db, dir, &mut key, run, entry.seq)?;
            event["content"] = match String::from_utf8(data) {
                Ok(text) => Value::String(text),
                Err(err) => Value::from(err.into_bytes()),
            };
        }
        events.push(event);
    }
    let mut result = json!({});
    result["events"] = Value::Array(events);
    Ok(result)
}

/// Remove only the local diagnostic files. Close active writers first.
pub fn clear(dir: &Path) -> io::Result<()> {
    match dir.symlink_metadata() {
        Ok(meta) if !meta.is_dir() => {
            return Err(io::Error::other("invalid diagnostics directory"));
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
        _ => {}
    }
    for name in [
        content::KEY_FILE,
        DB,
        "diagnostics.sqlite3-journal",
        "diagnostics.sqlite3-wal",
        "diagnostics.sqlite3-shm",
    ] {
        if let Err(e) = fs::remove_file(dir.join(name))
            && e.kind() != io::ErrorKind::NotFound
        {
            return Err(e);
        }
    }
    Ok(())
}
