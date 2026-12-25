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

#[test]
fn content_is_deduplicated_per_run_and_decrypted_only_on_request() -> io::Result<()> {
    with_dir(|dir| {
        assert_eq!(report(dir, false)?, json!({"events":[]}));
        Store::open(dir, 10)?.append(&[record()])?;
        let mut store = Store::open(dir, 9)?;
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
        assert!(Store::open(dir, 11).is_err());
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
        Store::open(dir, 10)?.append(&[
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
        Store::open(dir, 9)?;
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
fn runs_and_large_content_are_kept_without_a_limit() -> io::Result<()> {
    with_dir(|dir| {
        let large = vec![7; 1024 * 1024];
        for run in 0..30 {
            Store::open(dir, run)?.append(&[
                Record {
                    content: Some(large.clone()),
                    ..record()
                },
                Record {
                    name: "recording_closed",
                    content: None,
                    ..record()
                },
            ])?;
        }
        let runs = inspection::runs(dir)?;
        assert_eq!(runs.len(), 30);
        assert!(runs.iter().all(|run| run.closed && run.has_content));
        let first = inspection::events(dir, 0)?;
        assert_eq!(inspection::content(dir, 0, first[0].seq)?, large);
        Ok(())
    })
}

#[test]
fn clear_is_scoped_to_diagnostic_files() -> io::Result<()> {
    with_dir(|dir| {
        Store::open(dir, 0)?.append(&[record()])?;
        fs::write(dir.join("other"), b"keep")?;
        clear(dir)?;
        assert!(!dir.join(DB).exists());
        assert!(!dir.join(content::KEY_FILE).exists());
        assert_eq!(fs::read(dir.join("other"))?, b"keep");
        fs::remove_file(dir.join("other"))
    })
}
