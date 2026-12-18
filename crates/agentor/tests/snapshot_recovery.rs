use std::{error::Error, fs, process::Command};

use agentor_storage::{FileHistoryStore, FileVersionStore, HistoryPath, HistoryWorkspaceId};

#[test]
fn snapshot_recover_reconciles_only_the_acknowledged_prefix() -> Result<(), Box<dyn Error>> {
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    let before = "é".repeat(64 * 1024);
    let after = "ю\"\\\n".repeat(32 * 1024);
    for (tree, contents) in [
        ("base", &before),
        ("proposed", &after),
        ("current", &before),
    ] {
        fs::create_dir(root.join(tree))?;
        for file in ["a", "b"] {
            fs::write(root.join(tree).join(file), contents)?;
        }
    }
    let snapshot = |action: &str| {
        let mut command = Command::new(env!("CARGO_BIN_EXE_agentor"));
        command.current_dir(root).args([
            "snapshot",
            action,
            "--confirm",
            "--history-db",
            "history.db",
            "--versions-db",
            "versions.db",
            "--workspace-id",
            "destination",
        ]);
        command
    };
    let journal = root.join("history.db");
    let missing = snapshot("recover").arg("current").output()?;
    assert!(!missing.status.success());
    assert!(!journal.exists());
    drop(FileHistoryStore::open(&journal)?);
    let initial = fs::read(&journal)?;
    let applied = snapshot("apply")
        .args(["base", "proposed", "current", "a", "b"])
        .output()?;
    assert!(applied.status.success(), "{applied:?}");
    let complete = snapshot("recover").arg("current").output()?;
    assert!(complete.status.success(), "{complete:?}");
    let reported = String::from_utf8(complete.stdout)?;
    assert!(reported.contains("Confirmed \"a\"") && reported.contains("Confirmed \"b\""));
    // Recreate the durable state after writing b but before acknowledging it
    // and before committing the history transaction.
    fs::write(&journal, initial)?;
    let local = root.join("current/.agentor/local");
    let parent = fs::read_dir(local)?
        .collect::<Result<Vec<_>, _>>()?
        .into_iter()
        .find(|entry| {
            entry
                .file_name()
                .to_string_lossy()
                .starts_with("snapshots-")
        })
        .ok_or("missing standalone receipts")?;
    let receipts = fs::read_dir(parent.path())?
        .next()
        .ok_or("missing operation")??
        .path();
    fs::rename(receipts.join("1.confirmed"), receipts.join("1.started"))?;
    fs::write(root.join("current/a"), "manual")?;
    fs::rename(root.join("proposed"), root.join("detached"))?;
    let workspace = HistoryWorkspaceId::new("destination")?;
    // A moved receipt tree must not write history for a different destination,
    // even with the original databases and matching workspace ID.
    fs::rename(root.join("current"), root.join("relocated"))?;
    let relocated = snapshot("recover").arg("relocated").output()?;
    assert!(!relocated.status.success(), "{relocated:?}");
    assert!(String::from_utf8(relocated.stderr)?.contains("different workspace"));
    fs::rename(root.join("relocated"), root.join("current"))?;
    let unconfirmed = Command::new(env!("CARGO_BIN_EXE_agentor"))
        .current_dir(root)
        .args([
            "snapshot",
            "recover",
            "--history-db",
            "history.db",
            "--versions-db",
            "versions.db",
            "--workspace-id",
            "destination",
            "current",
        ])
        .output()?;
    assert!(!unconfirmed.status.success());
    assert!(
        FileHistoryStore::open(&journal)?
            .history(&workspace, &HistoryPath::new("a")?)?
            .is_empty()
    );
    for _ in 0..2 {
        let result = snapshot("recover").arg("current").output()?;
        assert!(!result.status.success());
        assert!(String::from_utf8(result.stdout)?.contains("Confirmed \"a\""));
        let diagnostic = String::from_utf8(result.stderr)?;
        assert!(diagnostic.contains("Outcome unknown") && diagnostic.contains("\"b\""));
        let store = FileHistoryStore::open(&journal)?;
        let entries = store.history(&workspace, &HistoryPath::new("a")?)?;
        let [entry] = entries.as_slice() else {
            return Err("expected exactly one confirmed history row".into());
        };
        let versions = FileVersionStore::open(root.join("versions.db"))?;
        for (revision, expected) in [
            (entry.change.before(), &before),
            (entry.change.after(), &after),
        ] {
            let version = &revision.ok_or("expected a saved version")?.version;
            assert!(versions.load(version)?.as_deref() == Some(expected.as_bytes()));
        }
        assert!(
            store
                .history(&workspace, &HistoryPath::new("b")?)?
                .is_empty()
        );
        assert_eq!(fs::read(root.join("current/a"))?, b"manual");
        assert!(fs::read(root.join("current/b"))? == after.as_bytes());
    }
    Ok(())
}
