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

pub(crate) struct Store {
    db: Connection,
    run: i64,
    key: Key,
    /// Set by `fail_next_append`; consumed by the next `append`.
    #[cfg(test)]
    fail_next: bool,
}

impl Store {
    pub(crate) fn open(dir: &Path, run: i64) -> io::Result<Self> {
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
        let empty: bool = tx
            .query_row("SELECT NOT EXISTS(SELECT 1 FROM blobs)", [], |r| r.get(0))
            .map_err(io::Error::other)?;
        let key = Key::load(dir, empty)?;
        tx.commit().map_err(io::Error::other)?;
        Ok(Self {
            db,
            run,
            key,
            #[cfg(test)]
            fail_next: false,
        })
    }

    /// Stores the whole batch or nothing.
    pub(crate) fn append(&mut self, batch: &[Record]) -> io::Result<()> {
        #[cfg(test)]
        if std::mem::take(&mut self.fail_next) {
            return Err(io::Error::other("disk is full"));
        }
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(io::Error::other)?;
        for record in batch {
            insert(&tx, &self.key, self.run, record)?;
        }
        tx.commit().map_err(io::Error::other)
    }

    /// Test hook: the next `append` fails with a plain database error, as if the
    /// disk were full; the batch is counted as lost and later appends succeed.
    #[cfg(test)]
    pub(crate) fn fail_next_append(&mut self) {
        self.fail_next = true;
    }
}

fn insert(db: &Connection, key: &Key, run: i64, record: &Record) -> io::Result<()> {
    let id = match &record.content {
        None => None,
        Some(bytes) => {
            let id = key.id(run, bytes);
            let known: bool = db
                .prepare_cached("SELECT EXISTS(SELECT 1 FROM blobs WHERE run=? AND id=?)")
                .and_then(|mut query| query.query_row(params![run, id.as_ref()], |r| r.get(0)))
                .map_err(io::Error::other)?;
            if !known {
                let data = key.seal(id.as_ref(), bytes)?;
                db.prepare_cached("INSERT INTO blobs(run,id,data) VALUES(?,?,?)")
                    .and_then(|mut put| put.execute(params![run, id.as_ref(), data]))
                    .map_err(io::Error::other)?;
            }
            Some(id)
        }
    };
    db.prepare_cached(
        "INSERT INTO events(run,elapsed_us,operation,parent,name,fields,blob_id)
             VALUES(?,?,?,?,?,?,?)",
    )
    .and_then(|mut event| {
        event.execute(params![
            run,
            record.elapsed_us as i64,
            record.operation,
            record.parent,
            record.name,
            record.fields.to_string(),
            id.as_ref().map(|tag| tag.as_ref())
        ])
    })
    .map(|_| ())
    .map_err(io::Error::other)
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
