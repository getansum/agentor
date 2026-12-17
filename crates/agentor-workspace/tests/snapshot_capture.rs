use std::error::Error;
use std::{fs, io};

use agentor_workspace::{
    SnapshotCaptureError, SnapshotChange, SnapshotEntry, SnapshotPath, SnapshotPlan,
    SnapshotPlanError, WorkspaceRoot,
};

#[test]
fn captures_binary_and_empty_files_and_confirms_missing_paths() -> Result<(), Box<dyn Error>> {
    let workspace = tempfile::tempdir()?;
    let dir = workspace.path().join("dir");
    fs::create_dir(&dir)?;
    let binary = vec![0, 255, b'\r', b'\n', 0];
    fs::write(dir.join("binary"), &binary)?;
    fs::write(dir.join("empty"), [])?;
    let root = WorkspaceRoot::new(workspace.path())?;
    let binary_path = SnapshotPath::new("dir/binary")?;
    let empty = SnapshotPath::new("dir/empty")?;
    let missing = SnapshotPath::new("dir/missing")?;
    let missing_parent = SnapshotPath::new("missing/nested/file")?;

    let plan = SnapshotPlan::capture(
        &root,
        [
            missing_parent.clone(),
            missing.clone(),
            empty.clone(),
            binary_path.clone(),
        ],
        binary.len(),
    )?;
    assert_eq!(
        plan.entries(),
        &[
            SnapshotEntry {
                path: binary_path,
                change: SnapshotChange::Contents(binary)
            },
            SnapshotEntry {
                path: empty,
                change: SnapshotChange::Contents(vec![])
            },
            SnapshotEntry {
                path: missing,
                change: SnapshotChange::Delete
            },
            SnapshotEntry {
                path: missing_parent,
                change: SnapshotChange::Delete
            },
        ]
    );
    Ok(())
}

#[test]
fn limits_total_bytes_across_files() -> Result<(), Box<dyn Error>> {
    let workspace = tempfile::tempdir()?;
    fs::write(workspace.path().join("a"), [0, 1])?;
    fs::write(workspace.path().join("b"), [2, 3])?;
    let root = WorkspaceRoot::new(workspace.path())?;
    let a = SnapshotPath::new("a")?;
    let b = SnapshotPath::new("b")?;

    assert!(matches!(
        SnapshotPlan::capture(&root, [b.clone(), a.clone()], 3),
        Err(SnapshotCaptureError::TooLarge { path, max_bytes: 3 }) if path == b
    ));
    assert!(matches!(
        SnapshotPlan::capture(&root, [a.clone()], 0),
        Err(SnapshotCaptureError::TooLarge { path, max_bytes: 0 }) if path == a
    ));
    assert_eq!(SnapshotPlan::capture(&root, [a, b], 4)?.entries().len(), 2);
    Ok(())
}

#[test]
fn rejects_wrong_types_and_missing_root() -> Result<(), Box<dyn Error>> {
    let workspace = tempfile::tempdir()?;
    let root_path = workspace.path().join("root");
    fs::create_dir_all(root_path.join("dir"))?;
    fs::write(root_path.join("file"), b"a")?;
    let root = WorkspaceRoot::new(&root_path)?;
    assert!(matches!(
        SnapshotPlan::capture(&root, [SnapshotPath::new("dir")?], 0),
        Err(SnapshotCaptureError::NotRegularFile { path }) if path == root.as_path().join("dir")
    ));
    assert!(matches!(
        SnapshotPlan::capture(&root, [SnapshotPath::new("file/child")?], 0),
        Err(SnapshotCaptureError::NotDirectory { path }) if path == root.as_path().join("file")
    ));

    fs::rename(&root_path, workspace.path().join("moved"))?;
    assert!(matches!(
        SnapshotPlan::capture(&root, [SnapshotPath::new("gone")?], 0),
        Err(SnapshotCaptureError::Inspect { path, source })
            if path == root.as_path() && source.kind() == io::ErrorKind::NotFound
    ));

    let missing = SnapshotPath::new("gone")?;
    assert!(matches!(
        SnapshotPlan::capture(&root, [missing.clone(), missing.clone()], 0),
        Err(SnapshotCaptureError::Plan(SnapshotPlanError::Duplicate { path })) if path == missing
    ));
    Ok(())
}

#[cfg(unix)]
#[test]
fn does_not_report_an_unsearchable_directory_as_missing() -> Result<(), Box<dyn Error>> {
    use std::os::unix::fs::PermissionsExt;

    let workspace = tempfile::tempdir()?;
    let root = WorkspaceRoot::new(workspace.path())?;
    let dir = root.as_path().join("private");
    fs::create_dir(&dir)?;
    let permissions = dir.metadata()?.permissions();
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o000))?;
    let system_result = fs::symlink_metadata(dir.join("missing"));
    let result = SnapshotPlan::capture(&root, [SnapshotPath::new("private/missing")?], 0);
    fs::set_permissions(&dir, permissions)?;

    // Администратор может обращаться к содержимому без права поиска.
    if matches!(system_result, Err(source) if source.kind() == io::ErrorKind::PermissionDenied) {
        assert!(matches!(
            result,
            Err(SnapshotCaptureError::Inspect { path, source })
                if path == dir.join("missing") && source.kind() == io::ErrorKind::PermissionDenied
        ));
    }
    Ok(())
}

#[cfg(any(unix, windows))]
#[test]
fn rejects_file_directory_and_dangling_links() -> Result<(), Box<dyn Error>> {
    #[cfg(unix)]
    use std::os::unix::fs::{symlink as symlink_dir, symlink as symlink_file};
    #[cfg(windows)]
    use std::os::windows::fs::{symlink_dir, symlink_file};

    let workspace = tempfile::tempdir()?;
    let outside = tempfile::tempdir()?;
    let external_file = outside.path().join("file");
    fs::write(&external_file, b"external")?;
    let root = WorkspaceRoot::new(workspace.path())?;

    let file_link = workspace.path().join("file-link");
    let create_link = symlink_file(&external_file, &file_link);
    #[cfg(windows)]
    if matches!(&create_link, Err(error) if error.raw_os_error() == Some(1314)) {
        // Windows requires Developer Mode or SeCreateSymbolicLinkPrivilege.
        return Ok(());
    }
    create_link?;
    symlink_dir(outside.path(), workspace.path().join("dir-link"))?;
    symlink_file(
        outside.path().join("missing"),
        workspace.path().join("dangling"),
    )?;

    for (requested, link) in [
        ("file-link", "file-link"),
        ("dir-link/file", "dir-link"),
        ("dir-link/missing", "dir-link"),
        ("dangling", "dangling"),
    ] {
        assert!(matches!(
            SnapshotPlan::capture(&root, [SnapshotPath::new(requested)?], 100),
            Err(SnapshotCaptureError::Link { path }) if path == root.as_path().join(link)
        ));
    }
    Ok(())
}
