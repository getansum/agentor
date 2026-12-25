//! Layout of the project-local `.agentor/local` area shared by the stores that
//! are not session state: file versions (`versions.sqlite3`) and the Undo
//! history (`history.sqlite3`). Nothing here opens or creates a database
//! implicitly; a path is only accepted when it is a real directory or a
//! regular file at its canonical location.
//!
//! The session state itself no longer lives in the project: conversations and
//! their records are in the Agentor Environment store.

use std::{
    error::Error,
    fs, io,
    path::{Path, PathBuf},
};

use agentor_workspace::WorkspaceRoot;

use crate::{
    ChangeSetId, FileHistoryStore, FileVersionStore, HistoryWorkspaceId, RecordedFileChange,
};

/// Creates `path` with owner-only permissions when it is missing, then checks
/// that it is a real directory at its canonical location.
pub fn ensure_directory(path: &Path) -> io::Result<()> {
    let builder = &mut fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    if let Err(error) = builder.create(path)
        && error.kind() != io::ErrorKind::AlreadyExists
    {
        return Err(error);
    }
    check_directory(path)
}

/// Rejects a missing, linked or non-canonical directory.
pub fn check_directory(path: &Path) -> io::Result<()> {
    if !fs::symlink_metadata(path)?.is_dir() || path.canonicalize()? != path {
        return Err(io::Error::other(format!(
            "Expected a project-local directory: {}",
            path.display()
        )));
    }
    Ok(())
}

/// Rejects a database file that is linked, replaced by a directory or not at
/// its canonical location. A missing file is fine: SQLite creates it.
pub fn check_file(path: &Path) -> io::Result<()> {
    match path.symlink_metadata() {
        Ok(meta) if meta.is_file() && path.canonicalize()? == path => Ok(()),
        Ok(_) => Err(io::Error::other(format!(
            "Expected a regular project file: {}",
            path.display()
        ))),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    }
}

/// `<directory>/<name>.sqlite3`, after checking the file and its SQLite sidecars.
pub fn database_path(directory: &Path, name: &str) -> io::Result<PathBuf> {
    for suffix in ["", "-journal", "-shm", "-wal"] {
        check_file(&directory.join(format!("{name}.sqlite3{suffix}")))?;
    }
    Ok(directory.join(format!("{name}.sqlite3")))
}

/// `<root>/.agentor/local`, created when missing and ignored by Git.
pub fn prepare_local_directory(root: &WorkspaceRoot) -> io::Result<PathBuf> {
    let project = root.as_path().join(".agentor");
    ensure_directory(&project)?;
    let local = project.join("local");
    ensure_directory(&local)?;
    let ignore = local.join(".gitignore");
    check_file(&ignore)?;
    match fs::File::create_new(&ignore) {
        Ok(mut file) => io::Write::write_all(&mut file, b"*\\n")?,
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(e),
    }
    Ok(local)
}

/// The existing project-local directory, without creating it.
pub fn local_directory(root: &WorkspaceRoot) -> io::Result<PathBuf> {
    let project = root.as_path().join(".agentor");
    check_directory(&project)?;
    let local = project.join("local");
    check_directory(&local)?;
    Ok(local)
}

/// The project-local store of recorded file versions, without creating it.
pub fn open_versions(root: &WorkspaceRoot) -> Result<FileVersionStore, Box<dyn Error>> {
    let local = local_directory(root)?;
    Ok(FileVersionStore::open(database_path(&local, "versions")?)?)
}

/// The file changes of one recorded change set in the project-local history.
pub fn recorded_publication(
    root: &WorkspaceRoot,
    change_set: &ChangeSetId,
) -> Result<Vec<RecordedFileChange>, Box<dyn Error>> {
    let local = local_directory(root)?;
    Ok(FileHistoryStore::read_existing_change_set(
        &database_path(&local, "history")?,
        &HistoryWorkspaceId::new("project")?,
        change_set,
    )?)
}
