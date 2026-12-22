use super::*;
use crate::test_support::with_dir;

const SECRET: &[u8] = b"secret prompt for diagnostics";

fn record() -> Record {
    Record {
        elapsed_us: 45,
        operation: 2,
        parent: 1,
        name: "model.request",
        fields: json!({"attempt":1}),
        content: Some(SECRET.to_vec()),
    }
}

/// Open `run` and store its recording_closed marker so retention may prune it.
fn closed_run(dir: &Path, run: i64, full: bool) -> io::Result<()> {
    Store::open(dir, run, full)?.append(&[Record {
        name: "recording_closed",
        content: None,
        ..record()
    }])?;
    Ok(())
}

fn run_count(store: &Store) -> i64 {
    store
        .db
        .query_row("SELECT count(*) FROM runs", [], |r| r.get(0))
        .map_err(io::Error::other)
        .unwrap_or_else(|error| panic!("cannot count runs: {error}"))
}

fn auto_vacuum(store: &Store) -> io::Result<i64> {
    store
        .db
        .query_row("PRAGMA auto_vacuum", [], |r| r.get(0))
        .map_err(io::Error::other)
}

#[test]
fn standard_drops_content_even_when_requested() -> io::Result<()> {
    with_dir(|dir| {
        assert_eq!(report(dir, false)?, json!({"events":[]}));
        Store::open(dir, 10, false)?.append(&[record()])?;
        assert!(!dir.join(content::KEY_FILE).exists());
        assert_eq!(
            report(dir, true)?,
            json!({"events":[{"elapsed_us":45,"operation":2,"parent":1,"name":"model.request","fields":{"attempt":1}}]})
        );
        assert!(
            !fs::read(dir.join(DB))?
                .windows(SECRET.len())
                .any(|v| v == SECRET)
        );
        Ok(())
    })
}

#[test]
fn full_deduplicates_per_run_and_only_decrypts_on_request() -> io::Result<()> {
    with_dir(|dir| {
        Store::open(dir, 10, true)?.append(&[record()])?;
        let mut store = Store::open(dir, 9, true)?;
        store.append(&[record(), record()])?;
        let count: i64 = store
            .db
            .query_row("SELECT count(DISTINCT id) FROM blobs", [], |r| r.get(0))
            .map_err(io::Error::other)?;
        assert_eq!(count, 2);
        assert!(
            !fs::read(dir.join(DB))?
                .windows(SECRET.len())
                .any(|v| v == SECRET)
        );
        let local = report(dir, true)?;
        assert_eq!(
            local["events"][1]["content"],
            "secret prompt for diagnostics"
        );
        assert!(local["events"].get(2).is_none());
        let public = report(dir, false)?;
        assert!(public["events"][0].get("content").is_none());
        store
            .db
            .execute("UPDATE blobs SET data=zeroblob(length(data))", [])
            .map_err(io::Error::other)?;
        assert!(report(dir, true).is_err());
        drop(store);
        fs::remove_file(dir.join(content::KEY_FILE))?;
        assert_eq!(report(dir, false)?, public);
        assert!(report(dir, true).is_err());
        assert!(Store::open(dir, 11, true).is_err());
        Ok(())
    })
}

#[test]
fn inspection_scopes_artifacts_to_run_and_event_and_needs_no_key_for_metadata() -> io::Result<()> {
    use inspection::{Run, content as artifact, events, runs};
    with_dir(|dir| {
        assert!(runs(dir)?.is_empty());
        assert!(events(dir, 10)?.is_empty());
        assert!(!dir.join(DB).exists());
        Store::open(dir, 10, true)?.append(&[
            record(),
            Record {
                content: Some(vec![0xff]),
                ..record()
            },
            Record {
                name: "recording_closed",
                content: None,
                ..record()
            },
        ])?;
        Store::open(dir, 9, false)?;
        let summaries = runs(dir)?;
        assert_eq!(
            summaries,
            [
                Run {
                    id: 9,
                    number: 2,
                    events: 0,
                    has_content: false,
                    closed: false
                },
                Run {
                    id: 10,
                    number: 1,
                    events: 3,
                    has_content: true,
                    closed: true
                },
            ]
        );
        let entries = events(dir, 10)?;
        assert_eq!(entries.len(), 3);
        assert_eq!(entries[0].fields, record().fields);
        assert!(entries[0].has_content);
        assert!(!entries[2].has_content);
        assert_eq!(artifact(dir, 10, entries[0].seq)?, SECRET);
        assert_eq!(artifact(dir, 10, entries[1].seq)?, [0xff]);
        assert!(artifact(dir, 9, entries[0].seq).is_err());
        assert!(artifact(dir, 10, entries[2].seq).is_err());
        fs::remove_file(dir.join(content::KEY_FILE))?;
        assert_eq!(runs(dir)?, summaries);
        assert_eq!(events(dir, 10)?, entries);
        assert!(artifact(dir, 10, entries[0].seq).is_err());
        assert!(!dir.join(content::KEY_FILE).exists());
        Ok(())
    })
}

#[test]
fn retention_prunes_only_closed_runs_beyond_retain() -> io::Result<()> {
    with_dir(|dir| {
        // A long Desktop run that is still recording when CLI commands start.
        let active = 100;
        let mut live = Store::open(dir, active, true)?;
        live.append(&[record(), record()])?;
        for run in 0..RETAIN + 3 {
            closed_run(dir, run, true)?;
        }
        // The store that performs the pruning: a plain, short CLI run.
        let store = Store::open(dir, 200, false)?;
        assert_eq!(
            run_count(&store),
            RETAIN + 2,
            "RETAIN closed runs plus the active run and this one"
        );
        let runs = inspection::runs(dir)?;
        assert!(runs.iter().any(|r| r.id == active && !r.closed));
        assert!(runs.iter().any(|r| r.id == 200 && !r.closed));
        // The newest RETAIN closed runs survive: 3..RETAIN+3.
        assert_eq!(runs.iter().filter(|r| r.closed).count(), RETAIN as usize);
        assert!(runs.iter().filter(|r| r.closed).all(|r| r.id >= 3));
        // The live process keeps writing to its row and its content is intact.
        live.append(&[record()])?;
        let events = inspection::events(dir, active)?;
        assert_eq!(events.len(), 3);
        assert_eq!(inspection::content(dir, active, events[0].seq)?, SECRET);
        Ok(())
    })
}

#[test]
fn fresh_database_shrinks_after_pruning() -> io::Result<()> {
    with_dir(|dir| {
        let mut store = Store::open(dir, 1, true)?;
        assert_eq!(auto_vacuum(&store)?, 1, "auto_vacuum FULL on a new file");
        // A live Desktop-style run: events stored, no recording_closed yet.
        store.append(&[record()])?;
        drop(store);
        let big = vec![0u8; 512 * 1024];
        // Run 1 exists without recording_closed and must survive the pruning below.
        for run in 2..=RETAIN + 2 {
            Store::open(dir, run, true)?.append(&[
                Record {
                    content: Some(big.clone()),
                    name: "tool_result",
                    ..record()
                },
                Record {
                    name: "recording_closed",
                    content: None,
                    ..record()
                },
            ])?;
        }
        let before = fs::metadata(dir.join(DB))?.len();
        let store = Store::open(dir, 999, false)?;
        // RETAIN newest closed runs, the still-open run 1 and the run just opened.
        assert_eq!(run_count(&store), RETAIN + 2);
        assert_eq!(
            crate::inspection::events(dir, 1)?
                .iter()
                .map(|entry| entry.name.as_str())
                .collect::<Vec<_>>(),
            ["model.request"],
            "the run without recording_closed must survive pruning with its events"
        );
        let after = fs::metadata(dir.join(DB))?.len();
        assert!(
            after < before,
            "freed pages must return to the file: {before} -> {after}"
        );
        Ok(())
    })
}

#[test]
fn legacy_database_without_auto_vacuum_still_opens_and_prunes() -> io::Result<()> {
    with_dir(|dir| {
        // A file created before auto_vacuum was enabled: tables exist, pragma is off.
        let legacy = Connection::open(dir.join(DB)).map_err(io::Error::other)?;
        legacy
            .execute_batch(
                "CREATE TABLE runs(seq INTEGER PRIMARY KEY, run INTEGER UNIQUE NOT NULL);
                 CREATE TABLE blobs(
                     run INTEGER REFERENCES runs(run) ON DELETE CASCADE,
                     id BLOB, data BLOB NOT NULL, PRIMARY KEY(run,id)
                 );
                 CREATE TABLE events(
                     seq INTEGER PRIMARY KEY, run INTEGER REFERENCES runs(run) ON DELETE CASCADE,
                     elapsed_us INTEGER, operation INTEGER, parent INTEGER, name TEXT, fields TEXT, blob_id BLOB
                 );
                 CREATE INDEX event_order ON events(run,seq);
                 INSERT INTO runs(run) VALUES (1), (2);
                 INSERT INTO events(run, elapsed_us, operation, parent, name, fields)
                 VALUES (1, 0, 0, 0, 'recording_closed', '{}');",
            )
            .map_err(io::Error::other)?;
        drop(legacy);
        let store = Store::open(dir, 3, false)?;
        assert_eq!(
            auto_vacuum(&store)?,
            0,
            "the pragma is a no-op on an existing file"
        );
        // Pruning still works there; only the file does not shrink by itself.
        for run in 4..RETAIN + 4 {
            closed_run(dir, run, false)?;
        }
        let store = Store::open(dir, 999, false)?;
        // Closed: 4..RETAIN+4 (RETAIN runs); open: 2, 3 and 999. Run 1 was the
        // oldest closed run and is gone.
        let runs = inspection::runs(dir)?;
        assert_eq!(runs.len() as i64, RETAIN + 3);
        assert_eq!(run_count(&store), RETAIN + 3);
        assert!(runs.iter().all(|r| r.id != 1));
        assert!(runs.iter().any(|r| r.id == 2 && !r.closed));
        assert_eq!(runs.iter().filter(|r| r.closed).count(), RETAIN as usize);
        Ok(())
    })
}

#[test]
fn append_distinguishes_a_removed_run_from_other_failures() -> io::Result<()> {
    with_dir(|dir| {
        let mut store = Store::open(dir, 5, true)?;
        store.fail_next_append();
        assert!(
            matches!(store.append(&[record()]), Err(AppendError::Io(_))),
            "a database error is recoverable"
        );
        store.append(&[record()])?;
        store.forget_run(5);
        assert!(
            matches!(store.append(&[record()]), Err(AppendError::RunRemoved)),
            "a foreign key failure on our only insert means the run is gone"
        );
        Ok(())
    })
}

#[test]
fn clear_is_scoped_to_diagnostic_files() -> io::Result<()> {
    with_dir(|dir| {
        closed_run(dir, 0, true)?;
        fs::write(dir.join("other"), b"keep")?;
        clear(dir)?;
        assert!(!dir.join(DB).exists());
        assert!(!dir.join(content::KEY_FILE).exists());
        assert_eq!(fs::read(dir.join("other"))?, b"keep");
        fs::remove_file(dir.join("other"))
    })
}
