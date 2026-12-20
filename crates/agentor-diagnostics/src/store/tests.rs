use super::*;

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

fn with_dir(test: impl FnOnce(&Path) -> io::Result<()>) -> io::Result<()> {
    let id = getrandom::u64().map_err(|_| io::Error::other("test directory id"))?;
    let dir = std::env::temp_dir().join(format!("agentor-diagnostics-{id}"));
    fs::create_dir(&dir)?;
    test(&dir)?;
    clear(&dir)?;
    fs::remove_dir(dir)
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
fn retention_removes_events_and_blobs_and_clear_is_scoped() -> io::Result<()> {
    with_dir(|dir| {
        Store::open(dir, 0, true)?.append(&[record()])?;
        for run in 1..RETAIN {
            Store::open(dir, run, false)?;
        }
        let store = Store::open(dir, RETAIN, false)?;
        let counts:(i64,i64,i64) = store.db.query_row("SELECT (SELECT count(*) FROM runs),(SELECT count(*) FROM events),(SELECT count(*) FROM blobs)", [], |r|Ok((r.get(0)?,r.get(1)?,r.get(2)?))).map_err(io::Error::other)?;
        assert_eq!(counts, (RETAIN, 0, 0));
        drop(store);
        fs::write(dir.join("other"), b"keep")?;
        clear(dir)?;
        assert!(!dir.join(DB).exists());
        assert!(!dir.join(content::KEY_FILE).exists());
        fs::remove_file(dir.join("other"))
    })
}
