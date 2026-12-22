//! Ownership and conservative cleanup for bounded, non-Git worker copies.
use std::{collections::BTreeMap, io::Read, path::Path};

use agentor_workspace::{SnapshotChange, SnapshotPlan};
use cap_fs_ext::{DirExt, FollowSymlinks, MetadataExt, OpenOptionsFollowExt, OpenOptionsSyncExt};
use cap_std::{
    ambient_authority,
    fs::{Dir, Metadata, OpenOptions},
};
use serde::{Deserialize, Serialize};

use super::{OwnedCheckout, Result, SnapshotPath, WorkspaceRoot};

const PREFIX: &str = "agentor-copy-";
use agentor_workspace_change::snapshot_preview::MANAGED_RECORD_BYTES as MAX_BYTES;

#[derive(PartialEq, Eq, Deserialize, Serialize)]
pub(super) struct PlainCheckout {
    identity: (u64, u64),
    entries: BTreeMap<String, Entry>,
}

#[derive(PartialEq, Eq, Deserialize, Serialize)]
enum Entry {
    Directory(PlainCheckout),
    File { digest: String, attributes: u32 },
}

impl PlainCheckout {
    pub(super) fn prepare(
        root: &WorkspaceRoot,
        selected: &[SnapshotPath],
        directories: &std::collections::BTreeSet<SnapshotPath>,
        storage: &Path,
    ) -> Result<OwnedCheckout> {
        let plan = SnapshotPlan::capture(root, selected.iter().cloned(), MAX_BYTES)?;
        let directory = tempfile::Builder::new()
            .prefix(PREFIX)
            .tempdir_in(storage)?;
        for dir in directories {
            std::fs::create_dir_all(directory.path().join(dir.as_path()))?;
        }
        for entry in plan.entries() {
            let parent = entry.path.as_path().parent().ok_or("missing file parent")?;
            let destination = directory.path().join(parent);
            std::fs::create_dir_all(destination)?;
            if let SnapshotChange::Contents(bytes) = &entry.change {
                std::fs::write(directory.path().join(entry.path.as_path()), bytes)?;
            }
        }
        let checkout = directory.path().canonicalize()?;
        let dir = Dir::open_ambient_dir(&checkout, ambient_authority())?;
        let mut remaining = MAX_BYTES;
        let plain = Self::capture(&dir, &mut remaining)?;
        drop(dir);
        let _ = directory.keep();
        Ok(OwnedCheckout {
            checkout,
            git: None,
            plain: Some(plain),
            storage: Some(storage.to_owned()),
        })
    }

    pub(super) fn inspect(&self, parent: &Path, checkout: &Path, remove: bool) -> Result<()> {
        let name = checkout
            .file_name()
            .and_then(|name| name.to_str())
            .filter(|name| name.starts_with(PREFIX))
            .ok_or("invalid plain checkout name")?;
        if checkout.parent() != Some(parent) || parent.canonicalize()? != parent {
            return Err("plain checkout storage path changed".into());
        }
        let parent = Dir::open_ambient_dir(parent, ambient_authority())?;
        let dir = parent.open_dir_nofollow(name)?;
        let mut remaining = MAX_BYTES;
        self.verify(&dir, &mut remaining)?;
        if !remove {
            return Ok(());
        }
        // Never recursively delete the tree. An unexpected arrival is not in the
        // manifest and will prevent removal of its containing directory.
        remaining = MAX_BYTES;
        self.remove_entries(&dir, &mut remaining)?;
        dir.remove_open_dir()?;
        Ok(())
    }

    fn capture(dir: &Dir, remaining: &mut usize) -> Result<Self> {
        let identity = directory_identity(dir)?;
        let mut entries = BTreeMap::new();
        for entry in dir.entries()? {
            let entry = entry?;
            let name = entry
                .file_name()
                .into_string()
                .map_err(|_| "non-UTF-8 checkout entry")?;
            let value = if entry.file_type()?.is_dir() {
                Entry::Directory(Self::capture(&dir.open_dir_nofollow(&name)?, remaining)?)
            } else {
                file_entry(dir, &name, remaining)?
            };
            entries.insert(name, value);
        }
        Ok(Self { identity, entries })
    }

    pub(super) fn check_root(&self, path: &Path) -> Result<()> {
        self.verify_identity(&Dir::open_ambient_dir(path, ambient_authority())?)
    }

    fn verify_identity(&self, dir: &Dir) -> Result<()> {
        if directory_identity(dir)? != self.identity {
            return Err("plain checkout directory identity changed".into());
        }
        Ok(())
    }

    fn verify(&self, dir: &Dir, remaining: &mut usize) -> Result<()> {
        self.verify_identity(dir)?;
        let mut count = 0;
        for entry in dir.entries()? {
            let name = entry?
                .file_name()
                .into_string()
                .map_err(|_| "non-UTF-8 checkout entry")?;
            match self.entries.get(&name) {
                Some(Entry::Directory(child)) => {
                    child.verify(&dir.open_dir_nofollow(&name)?, remaining)?
                }
                Some(value) if *value == file_entry(dir, &name, remaining)? => (),
                _ => {
                    return Err(format!(
                        "plain checkout has a changed or unexpected entry: {name}"
                    )
                    .into());
                }
            }
            count += 1;
        }
        if count != self.entries.len() {
            return Err("plain checkout entries are missing".into());
        }
        Ok(())
    }

    fn remove_entries(&self, dir: &Dir, remaining: &mut usize) -> Result<()> {
        self.verify_identity(dir)?;
        for (name, value) in &self.entries {
            match value {
                Entry::Directory(child) => {
                    let child_dir = dir.open_dir_nofollow(name)?;
                    child.remove_entries(&child_dir, remaining)?;
                    child_dir.remove_open_dir()?;
                }
                _ if *value == file_entry(dir, name, remaining)? => dir.remove_file(name)?,
                _ => {
                    return Err(
                        format!("plain checkout entry changed during cleanup: {name}").into(),
                    );
                }
            }
        }
        Ok(())
    }
}

fn directory_identity(dir: &Dir) -> Result<(u64, u64)> {
    let metadata = dir.dir_metadata()?;
    reject_reparse_point(&metadata)?;
    Ok((metadata.dev(), metadata.ino()))
}

fn file_entry(dir: &Dir, name: &str, remaining: &mut usize) -> Result<Entry> {
    let metadata = dir.symlink_metadata(name)?;
    reject_reparse_point(&metadata)?;
    if !metadata.is_file() {
        return Err(format!("not a regular checkout file: {name}").into());
    }
    let mut options = OpenOptions::new();
    options.read(true).follow(FollowSymlinks::No).nonblock(true);
    let file = dir.open_with(name, &options)?;
    let metadata = file.metadata()?;
    reject_reparse_point(&metadata)?;
    if !metadata.is_file() || metadata.nlink() != 1 || metadata.len() > *remaining as u64 {
        return Err(format!("unexpected type, link count or size of checkout file: {name}").into());
    }
    let mut bytes = Vec::new();
    file.take(*remaining as u64 + 1).read_to_end(&mut bytes)?;
    *remaining = remaining
        .checked_sub(bytes.len())
        .ok_or("checkout exceeds copy budget")?;
    Ok(Entry::File {
        digest: blake3::hash(&bytes).to_hex().to_string(),
        attributes: attributes(&metadata),
    })
}

fn reject_reparse_point(metadata: &Metadata) -> Result<()> {
    #[cfg(windows)]
    if attributes(metadata) & 0x400 != 0 {
        return Err("checkout contains a reparse point".into());
    }
    if metadata.is_symlink() {
        return Err("checkout contains a symbolic link".into());
    }
    Ok(())
}

#[cfg(unix)]
fn attributes(metadata: &Metadata) -> u32 {
    cap_std::fs::MetadataExt::mode(metadata)
}

#[cfg(windows)]
fn attributes(metadata: &Metadata) -> u32 {
    // The archive bit may be set after restoring otherwise identical contents.
    cap_std::fs::MetadataExt::file_attributes(metadata) & !0x20
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn removes_nested_copy_without_touching_source() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let source = temp.path().join("source");
        fs::create_dir_all(source.join("nested"))?;
        fs::write(source.join("nested/file"), "source")?;
        let root = WorkspaceRoot::new(&source)?;
        let storage = temp.path().canonicalize()?;
        let owned = PlainCheckout::prepare(
            &root,
            &[SnapshotPath::new("nested/file")?],
            &Default::default(),
            &storage,
        )?;
        let baseline = owned.plain.ok_or("missing cleanup baseline")?;

        #[cfg(unix)]
        {
            let restored = owned.checkout.join("restored");
            let nested = owned.checkout.join("nested");
            fs::rename(&nested, &restored)?;
            std::os::unix::fs::symlink(source.join("nested"), &nested)?;
            assert!(baseline.inspect(&storage, &owned.checkout, true).is_err());
            assert_eq!(fs::read_to_string(restored.join("file"))?, "source");
            fs::remove_file(&nested)?;
            fs::rename(restored, nested)?;
        }

        baseline.inspect(&storage, &owned.checkout, true)?;
        assert!(!owned.checkout.exists());
        assert_eq!(fs::read_to_string(source.join("nested/file"))?, "source");
        Ok(())
    }
}
