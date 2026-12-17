use std::fs;

use super::*;

fn roots(directory: &Path) -> std::io::Result<[std::path::PathBuf; 3]> {
    let roots = ["base", "proposed", "current"].map(|tree| directory.join(tree));
    for root in &roots {
        fs::create_dir(root)?;
    }
    Ok(roots)
}

#[test]
fn displays_only_pending_changes_in_path_order() -> Result<(), Box<dyn std::error::Error>> {
    let directory = tempfile::tempdir()?;
    let [base, proposed, current] = roots(directory.path())?;
    let created = "a new\u{202e}.bin";
    fs::write(proposed.join(created), b"\0private bytes\xff")?;
    for root in [&base, &current] {
        fs::write(root.join("b"), b"before")?;
        fs::write(root.join("c"), b"delete me")?;
    }
    fs::write(proposed.join("b"), b"after")?;
    let preview = |paths: &[&str]| {
        let paths = paths
            .iter()
            .map(|path| SnapshotPath::new(*path))
            .collect::<Result<_, _>>()?;
        Ok::<_, Box<dyn std::error::Error>>(check(
            &base,
            &proposed,
            &current,
            paths,
            SnapshotTransferMode::Strict,
        )?)
    };
    assert_eq!(
        preview(&["c", "b", created])?.to_string(),
        "Snapshot transfer:\n  Create \"a new\\u{202e}.bin\"\n  Modify \"b\"\n  Delete \"c\""
    );
    assert_eq!(
        preview(&["absent"])?.to_string(),
        "Snapshot transfer: no pending changes"
    );
    Ok(())
}

#[test]
fn displays_auto_merged_modifications_in_path_order() -> Result<(), Box<dyn std::error::Error>> {
    let directory = tempfile::tempdir()?;
    let [base, proposed, current] = roots(directory.path())?;
    for path in ["a", "b"] {
        fs::write(base.join(path), b"old title\r\nunchanged\r\nold footer\r\n")?;
        fs::write(
            proposed.join(path),
            b"new title\r\nunchanged\r\nold footer\r\n",
        )?;
        fs::write(
            current.join(path),
            b"old title\r\nunchanged\r\nlocal footer",
        )?;
    }
    let paths = vec![SnapshotPath::new("b")?, SnapshotPath::new("a")?];
    let preview = check(
        &base,
        &proposed,
        &current,
        paths,
        SnapshotTransferMode::AutoMerge,
    )?;
    assert_eq!(
        preview.to_string(),
        "Snapshot transfer:\n  Modify \"a\"\n  Modify \"b\""
    );
    Ok(())
}
