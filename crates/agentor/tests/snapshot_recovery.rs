use std::{error::Error, fs, process::Command};

use agentor_storage::{FileHistoryStore, HistoryPath, HistoryWorkspaceId};

#[test]
fn snapshot_recover_reconciles_only_the_acknowledged_prefix() -> Result<(), Box<dyn Error>> {
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    for (tree, contents) in [("base", "old"), ("proposed", "new"), ("current", "old")] {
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
    fs::remove_dir_all(root.join("proposed"))?;
    let workspace = HistoryWorkspaceId::new("destination")?;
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
        assert_eq!(store.history(&workspace, &HistoryPath::new("a")?)?.len(), 1);
        assert!(
            store
                .history(&workspace, &HistoryPath::new("b")?)?
                .is_empty()
        );
        assert_eq!(fs::read(root.join("current/a"))?, b"manual");
        assert_eq!(fs::read(root.join("current/b"))?, b"new");
    }
    Ok(())
}
