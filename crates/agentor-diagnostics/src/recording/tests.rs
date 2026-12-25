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
        let mut store = Store::open(dir, run)?;
        let (tx, rx) = sync_channel::<Record>(16);
        let dropped = Arc::new(AtomicU64::new(0));
        // The first append fails with a database error; later ones succeed again.
        store.fail_next_append();
        let writer = {
            let dropped = Arc::clone(&dropped);
            thread::spawn(move || drain(store, rx, &dropped, Instant::now()))
        };
        tx.send(record("first"))
            .map_err(|_| io::Error::other("sender dropped"))?;
        // Wait until the writer has handled the first batch on its own, so the next
        // record forms a separate batch that succeeds.
        let deadline = Instant::now() + Duration::from_secs(10);
        while dropped.load(Relaxed) == 0 {
            assert!(
                Instant::now() < deadline,
                "writer did not process the first batch"
            );
            thread::sleep(Duration::from_millis(1));
        }
        tx.send(record("second"))
            .map_err(|_| io::Error::other("sender dropped"))?;
        drop(tx);
        writer
            .join()
            .map_err(|_| io::Error::other("writer panicked"))?;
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
fn writer_reports_a_clean_close() -> io::Result<()> {
    with_dir(|dir| {
        let run = 9;
        let store = Store::open(dir, run)?;
        let (tx, rx) = sync_channel::<Record>(16);
        tx.send(record("event"))
            .map_err(|_| io::Error::other("sender dropped"))?;
        drop(tx);
        drain(store, rx, &AtomicU64::new(0), Instant::now());
        assert_eq!(names(dir, run)?, ["event", "recording_closed"]);
        Ok(())
    })
}
