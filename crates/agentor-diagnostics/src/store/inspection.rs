//! Read-only snapshots of retained runs. Only `content` requires the private key.
use super::{read_content, reader};
use serde_json::Value;
use std::{io, path::Path};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Run {
    /// Random identifier used for lookups, not the display number.
    pub id: i64,
    pub number: i64,
    pub events: usize,
    pub has_content: bool,
    /// A recording_closed marker was received. Interrupted runs may lack it.
    pub closed: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    pub seq: i64,
    pub operation: i64,
    pub parent: i64,
    pub elapsed_us: u64,
    pub name: String,
    pub fields: Value,
    pub has_content: bool,
}

/// Newest first, including runs that have not flushed any events yet.
pub fn runs(dir: &Path) -> io::Result<Vec<Run>> {
    let Some(db) = reader(dir)? else {
        return Ok(Vec::new());
    };
    let mut query = db.prepare(
        "SELECT r.run, r.seq, count(e.seq), count(e.blob_id)>0, count(*) FILTER (WHERE e.name='recording_closed')>0
         FROM runs r LEFT JOIN events e ON e.run=r.run
         GROUP BY r.seq ORDER BY r.seq DESC",
    ).map_err(io::Error::other)?;
    query
        .query_map([], |row| {
            Ok(Run {
                id: row.get(0)?,
                number: row.get(1)?,
                events: row.get::<_, isize>(2)? as usize,
                has_content: row.get(3)?,
                closed: row.get(4)?,
            })
        })
        .map_err(io::Error::other)?
        .collect::<rusqlite::Result<_>>()
        .map_err(io::Error::other)
}

// Only report passes NULL to select the latest run within the same snapshot.
pub(super) const EVENTS: &str = "SELECT seq, operation, parent, elapsed_us, name, fields, blob_id IS NOT NULL, run
    FROM events WHERE run=coalesce(?, (SELECT run FROM runs ORDER BY seq DESC LIMIT 1)) ORDER BY seq";

pub(super) fn entry(row: &rusqlite::Row<'_>) -> io::Result<Entry> {
    let fields: String = row.get(5).map_err(io::Error::other)?;
    Ok(Entry {
        seq: row.get(0).map_err(io::Error::other)?,
        operation: row.get(1).map_err(io::Error::other)?,
        parent: row.get(2).map_err(io::Error::other)?,
        elapsed_us: u64::try_from(row.get::<_, i64>(3).map_err(io::Error::other)?)
            .map_err(io::Error::other)?,
        name: row.get(4).map_err(io::Error::other)?,
        fields: serde_json::from_str(&fields)?,
        has_content: row.get(6).map_err(io::Error::other)?,
    })
}

/// Metadata in recording order. Absent or expired runs return an empty list.
pub fn events(dir: &Path, run: i64) -> io::Result<Vec<Entry>> {
    let Some(db) = reader(dir)? else {
        return Ok(Vec::new());
    };
    let mut query = db.prepare(EVENTS).map_err(io::Error::other)?;
    let mut rows = query.query([run]).map_err(io::Error::other)?;
    let mut entries = Vec::new();
    while let Some(row) = rows.next().map_err(io::Error::other)? {
        entries.push(entry(row)?);
    }
    Ok(entries)
}

/// Open only the requested event's artifact. Missing content or key is an error.
pub fn content(dir: &Path, run: i64, seq: i64) -> io::Result<Vec<u8>> {
    let db = reader(dir)?.ok_or(io::ErrorKind::NotFound)?;
    read_content(&db, dir, &mut None, run, seq)
}
