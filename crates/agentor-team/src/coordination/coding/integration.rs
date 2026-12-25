//! Bind a coordinator's review to the integrated files and worker attempt.
use std::{collections::BTreeMap, io};

use cap_fs_ext::{DirExt, FollowSymlinks, OpenOptionsFollowExt};
use cap_std::{
    ambient_authority,
    fs::{Dir, File, OpenOptions},
};

use super::{Result, SnapshotPath, WorkspaceRoot};
use agentor_storage::project_local;

pub(super) fn revision(root: &WorkspaceRoot, work: &super::SavedWork) -> Result<String> {
    let mut paths: Vec<_> = work.snapshot.paths().map(str::to_owned).collect();
    if paths.is_empty() {
        return Err("no valid worker changes to review".into());
    }
    paths.sort_unstable();
    let mut digest = blake3::Hasher::new();
    digest.update(work.attempt.as_str().as_bytes());
    digest.update(inputs_version(root, &paths)?.as_bytes());
    Ok(digest.finalize().to_hex().to_string())
}

fn hash_field(digest: &mut blake3::Hasher, bytes: &[u8]) {
    digest.update(&(bytes.len() as u64).to_le_bytes());
    digest.update(bytes);
}

fn inputs_version(root: &WorkspaceRoot, paths: &[String]) -> Result<String> {
    let mut digest = blake3::Hasher::new();
    for name in paths {
        let path = SnapshotPath::new(name)?;
        hash_field(&mut digest, name.as_bytes());
        match open_input(root, &path)? {
            None => {
                digest.update(&[0]);
            }
            Some(mut file) => {
                digest.update(&[1]);
                digest.update(
                    file_version(&mut file)
                        .map_err(|e| format!("cannot hash integrated file {name:?}: {e}"))?
                        .as_bytes(),
                );
            }
        }
    }
    Ok(digest.finalize().to_hex().to_string())
}

fn file_version(file: &mut File) -> io::Result<blake3::Hash> {
    let before = file.metadata()?;
    let mut digest = blake3::Hasher::new();
    digest.update_reader(&mut *file)?;
    let after = file.metadata()?;
    if before.modified()? != after.modified()? || before.len() != after.len() {
        return Err(io::Error::other("input changed while being hashed"));
    }
    Ok(digest.finalize())
}

fn open_input(root: &WorkspaceRoot, path: &SnapshotPath) -> Result<Option<File>> {
    fn open(root: &WorkspaceRoot, path: &SnapshotPath) -> io::Result<File> {
        let mut dir = Dir::open_ambient_dir(root.as_path(), ambient_authority())?;
        let mut components = path.as_str().split('/');
        let file = components
            .next_back()
            .ok_or_else(|| io::Error::other("snapshot path has no filename"))?;
        for component in components {
            dir = dir.open_dir_nofollow(component)?;
        }
        if !dir.symlink_metadata(file)?.is_file() {
            return Err(io::Error::other(
                "not a regular file (links are not followed)",
            ));
        }
        let mut options = OpenOptions::new();
        options.read(true).follow(FollowSymlinks::No);
        let file = dir.open_with(file, &options)?;
        if !file.metadata()?.is_file() {
            return Err(io::Error::other("not a regular file"));
        }
        Ok(file)
    }
    match open(root, path) {
        Ok(file) => Ok(Some(file)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(format!("cannot version input {:?}: {error}", path.as_str()).into()),
    }
}

pub(super) fn validate_publication(root: &WorkspaceRoot, change_set: &str) -> Result<()> {
    let records =
        project_local::recorded_publication(root, &agentor_storage::ChangeSetId::new(change_set)?)?;
    if records.is_empty() {
        return Err("missing publication history".into());
    }
    let mut paths = BTreeMap::new();
    for entry in &records {
        let change = &entry.change;
        let revision = change
            .after()
            .or_else(|| change.before())
            .ok_or("missing publication path")?;
        paths.insert(SnapshotPath::new(revision.path.as_str())?, change);
    }
    for (path, change) in paths {
        match open_input(root, &path)? {
            None if change.after().is_none() => (),
            Some(mut file) if change.after().is_some() => {
                let hash = file_version(&mut file)?;
                if change
                    .before()
                    .is_some_and(|before| before.version.as_str() == hash.to_hex().as_str())
                {
                    return Err(
                        "published content was reverted; restore the worker change before acceptance"
                            .into(),
                    );
                }
            }
            _ => return Err("published creation or deletion was reversed".into()),
        }
    }
    Ok(())
}
