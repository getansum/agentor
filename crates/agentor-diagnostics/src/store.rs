//! Local diagnostics database. Public reports never need to read the key or blobs.
mod content;
pub mod inspection;
#[cfg(test)]
mod tests;

use crate::Record;
use content::Key;
use rusqlite::{Connection, OpenFlags, TransactionBehavior, params};
use serde_json::{Value, json};
use std::{fs, io, path::Path};

const DB: &str = "diagnostics.sqlite3";
const RETAIN: i64 = 20;

pub(crate) struct Store {
    db: Connection,
    run: i64,
    key: Option<Key>,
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
        tx.execute(
            "DELETE FROM runs WHERE seq NOT IN (SELECT seq FROM runs ORDER BY seq DESC LIMIT ?)",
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
        Ok(Self { db, run, key })
    }

    pub(crate) fn append(&mut self, batch: &[Record]) -> io::Result<()> {
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(io::Error::other)?;
        {
            let mut event = tx
                .prepare(
                    "INSERT INTO events(run,elapsed_us,operation,parent,name,fields,blob_id)
                         VALUES(?,?,?,?,?,?,?)",
                )
                .map_err(io::Error::other)?;
            let mut exists = tx
                .prepare("SELECT EXISTS(SELECT 1 FROM blobs WHERE run=? AND id=?)")
                .map_err(io::Error::other)?;
            let mut put = tx
                .prepare("INSERT INTO blobs(run,id,data) VALUES(?,?,?)")
                .map_err(io::Error::other)?;
            for record in batch {
                let id = if let (Some(key), Some(bytes)) = (&self.key, &record.content) {
                    let id = key.id(self.run, bytes);
                    let found: bool = exists
                        .query_row(params![self.run, id.as_ref()], |r| r.get(0))
                        .map_err(io::Error::other)?;
                    if !found {
                        let data = key.seal(id.as_ref(), bytes)?;
                        put.execute(params![self.run, id.as_ref(), data])
                            .map_err(io::Error::other)?;
                    }
                    Some(id)
                } else {
                    None
                };
                event
                    .execute(params![
                        self.run,
                        record.elapsed_us as i64,
                        record.operation,
                        record.parent,
                        record.name,
                        record.fields.to_string(),
                        id.as_ref().map(|tag| tag.as_ref())
                    ])
                    .map_err(io::Error::other)?;
            }
        }
        tx.commit().map_err(io::Error::other)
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
