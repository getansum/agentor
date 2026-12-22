use super::*;
use crate::test_support::with_dir;
use std::time::Duration;

fn record(name: &'static str) -> Record {
    Record {
        elapsed_us: 1,
        operation: 0,
        parent: 0,
        name,
        fields: json!({}),
        content: None,
    }
}

fn health() -> Health {
    Health {
        dropped: AtomicU64::new(0),
        bytes: AtomicUsize::new(0),
    }
}

/// Names of the events stored for `run`, in order.
fn names(dir: &Path, run: i64) -> io::Result<Vec<String>> {
    Ok(crate::inspection::events(dir, run)?
        .into_iter()
        .map(|entry| entry.name)
        .collect())
}

#[test]
fn writer_marks_lost_events_after_a_failed_append() -> io::Result<()> {
    with_dir(|dir| {
        let run = 7;
        let mut store = Store::open(dir, run, false)?;
        let (tx, rx) = sync_channel::<Record>(16);
        let health = Arc::new(health());
        // The first append fails with a database error; later ones succeed again.
        store.fail_next_append();
        let writer = {
            let health = Arc::clone(&health);
            thread::spawn(move || drain(store, rx, &health, Instant::now()))
        };
        tx.send(record("first"))
            .map_err(|_| io::Error::other("sender dropped"))?;
        // Wait until the writer has handled the first batch on its own, so the next
        // record forms a separate batch that succeeds.
        let deadline = Instant::now() + Duration::from_secs(10);
        while health.dropped.load(Relaxed) == 0 {
            assert!(
                Instant::now() < deadline,
                "writer did not process the first batch"
            );
            thread::sleep(Duration::from_millis(1));
        }
        tx.send(record("second"))
            .map_err(|_| io::Error::other("sender dropped"))?;
        drop(tx);
        assert_eq!(
            writer
                .join()
                .map_err(|_| io::Error::other("writer panicked"))?,
            Outcome::Closed
        );
        // The marker is stored with the next successful batch, so it follows the
        // first record that made it into the database again.
        assert_eq!(
            names(dir, run)?,
            ["second", "recording_write_failed", "recording_closed"]
        );
        let closed = crate::inspection::events(dir, run)?
            .pop()
            .map(|entry| entry.fields);
        assert_eq!(closed, Some(json!({"dropped":1,"write_failures":1})));
        Ok(())
    })
}

#[test]
fn writer_stops_when_the_run_is_removed() -> io::Result<()> {
    with_dir(|dir| {
        let run = 8;
        let mut store = Store::open(dir, run, false)?;
        let (tx, rx) = sync_channel::<Record>(16);
        let health = health();
        // Another process pruned or cleared this run.
        store.forget_run(run);
        tx.send(record("lost"))
            .map_err(|_| io::Error::other("sender dropped"))?;
        tx.send(record("also lost"))
            .map_err(|_| io::Error::other("sender dropped"))?;
        drop(tx);
        assert_eq!(
            drain(store, rx, &health, Instant::now()),
            Outcome::RunRemoved
        );
        assert_eq!(health.dropped.load(Relaxed), 2);
        assert!(names(dir, run)?.is_empty());
        Ok(())
    })
}

#[test]
fn writer_reports_a_clean_close() -> io::Result<()> {
    with_dir(|dir| {
        let run = 9;
        let store = Store::open(dir, run, false)?;
        let (tx, rx) = sync_channel::<Record>(16);
        tx.send(record("event"))
            .map_err(|_| io::Error::other("sender dropped"))?;
        drop(tx);
        assert_eq!(drain(store, rx, &health(), Instant::now()), Outcome::Closed);
        assert_eq!(names(dir, run)?, ["event", "recording_closed"]);
        Ok(())
    })
}

#[test]
fn writer_releases_content_budget_of_unstored_records() -> io::Result<()> {
    with_dir(|dir| {
        let run = 10;
        let mut store = Store::open(dir, run, false)?;
        let (tx, rx) = sync_channel::<Record>(16);
        let health = health();
        store.forget_run(run);
        tx.send(Record {
            content: Some(vec![0; 1024]),
            ..record("with content")
        })
        .map_err(|_| io::Error::other("sender dropped"))?;
        drop(tx);
        health.bytes.store(1024, Relaxed);
        assert_eq!(
            drain(store, rx, &health, Instant::now()),
            Outcome::RunRemoved
        );
        assert_eq!(health.bytes.load(Relaxed), 0);
        Ok(())
    })
}
