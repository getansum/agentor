//! Durable publication intent and acknowledgements. Recovery never writes to the worktree.
use std::{
    error::Error,
    fs,
    io::{self, Read, Write},
    path::{Path, PathBuf},
};

use agentor_storage::{ChangeSetId, FileChange, FileRevision, FileVersionId, HistoryPath};
use agentor_workspace::{SnapshotDifference, SnapshotPath, SnapshotTransition};
use serde::{Deserialize, Serialize};

use crate::{WorkspaceRoot, tools::HistoryRecording};

type Result<T> = std::result::Result<T, Box<dyn Error>>;

#[derive(Serialize, Deserialize)]
struct Manifest {
    root: PathBuf,
    workspace: String,
    change_set: String,
    changes: Vec<Reference>,
}

#[derive(Serialize, Deserialize)]
struct Reference {
    path: String,
    before: Option<String>,
    after: Option<String>,
}

pub(super) struct Receipts<'a> {
    directory: &'a Path,
    changes: Vec<FileChange>,
}

impl<'a> Receipts<'a> {
    pub(super) fn prepare(
        root: &WorkspaceRoot,
        directory: &'a Path,
        pending: &[SnapshotDifference<'_>],
        recording: &mut HistoryRecording<'_>,
    ) -> Result<Self> {
        check_directory(root, directory)?;
        let mut references = Vec::new();
        let mut changes = Vec::new();
        for edit in pending {
            let (before, after) = match edit.transition {
                SnapshotTransition::Modify { before, after } => (Some(before), Some(after)),
                SnapshotTransition::Create { after } => (None, Some(after)),
                SnapshotTransition::Delete { before } => (Some(before), None),
            };
            let mut put = |bytes: &[u8]| -> Result<String> {
                text(bytes)?;
                Ok(recording.versions.put(bytes)?.as_str().to_owned())
            };
            let reference = Reference {
                path: edit.path.as_str().to_owned(),
                before: before.map(&mut put).transpose()?,
                after: after.map(&mut put).transpose()?,
            };
            changes.push(reference.change(root)?);
            references.push(reference);
        }
        let manifest = Manifest {
            root: root.as_path().to_owned(),
            workspace: recording.workspace.as_str().to_owned(),
            change_set: recording.change_set.as_str().to_owned(),
            changes: references,
        };
        let mut file = tempfile::NamedTempFile::new_in(directory)?;
        serde_json::to_writer(&mut file, &manifest)?;
        file.flush()?;
        file.as_file().sync_all()?;
        file.persist_noclobber(directory.join("manifest.json"))?;
        // Allocate recovery metadata before the first workspace write. Rename
        // markers in place; confirmation failure must not erase the intent.
        for index in 0..changes.len() {
            fs::File::create_new(directory.join(format!("{index}.pending")))?.sync_all()?;
        }
        sync_directory(directory)?;
        Ok(Self { directory, changes })
    }

    pub(super) fn start(&self, index: usize) -> io::Result<()> {
        self.advance(index, "pending", "started")
    }

    pub(super) fn confirm(&self, index: usize) -> io::Result<()> {
        self.advance(index, "started", "confirmed")
    }

    fn advance(&self, index: usize, from: &str, to: &str) -> io::Result<()> {
        fs::rename(
            self.directory.join(format!("{index}.{from}")),
            self.directory.join(format!("{index}.{to}")),
        )?;
        sync_directory(self.directory)
    }

    pub(super) fn record(
        self,
        recording: HistoryRecording<'_>,
        count: usize,
    ) -> Result<Option<ChangeSetId>> {
        record(recording, &self.changes[..count])
    }
}

#[derive(Default)]
pub(crate) struct Recovery {
    pub(crate) unknown_paths: Vec<SnapshotPath>,
}

pub(crate) fn recover(
    root: &WorkspaceRoot,
    directory: &Path,
    recording: HistoryRecording<'_>,
    already_recorded: bool,
) -> Result<Recovery> {
    check_directory(root, directory)?;
    let manifest_path = directory.join("manifest.json");
    match manifest_path.symlink_metadata() {
        Ok(metadata) if metadata.is_file() => (),
        Ok(_) => return Err("invalid publication manifest".into()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            for entry in fs::read_dir(directory)? {
                let entry = entry?;
                if matches!(
                    entry.path().extension().and_then(|s| s.to_str()),
                    Some("pending" | "started" | "confirmed")
                ) {
                    return Err(
                        "publication manifest is missing; marker paths cannot be reconciled".into(),
                    );
                }
            }
            if !already_recorded {
                recover_legacy(root, directory, recording)?;
            }
            return Ok(Recovery::default());
        }
        Err(error) => return Err(error.into()),
    }
    let manifest: Manifest =
        serde_json::from_reader(io::BufReader::new(fs::File::open(manifest_path)?))?;
    if manifest.root != root.as_path()
        || manifest.workspace != recording.workspace.as_str()
        || manifest.change_set != recording.change_set.as_str()
    {
        return Err("publication manifest belongs to a different workspace or change set".into());
    }
    let mut changes = Vec::new();
    let mut unknown_paths = Vec::new();
    let mut distinct = std::collections::BTreeSet::new();
    let mut prefix_ended = false;
    for (index, reference) in manifest.changes.into_iter().enumerate() {
        let change = reference.change(root)?;
        let path = SnapshotPath::new(&reference.path)?;
        if !distinct.insert(path.clone()) {
            return Err("duplicate publication receipt path".into());
        }
        let exists = |state| -> Result<bool> {
            let marker = directory.join(format!("{index}.{state}"));
            match marker.symlink_metadata() {
                Ok(meta) if meta.is_file() && meta.len() == 0 => Ok(true),
                Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
                _ => Err("invalid publication receipt marker".into()),
            }
        };
        if exists("confirmed")? {
            if prefix_ended || exists("started")? || exists("pending")? {
                return Err("publication acknowledgements are not a confirmed prefix".into());
            }
            for version in change.before().into_iter().chain(change.after()) {
                if recording
                    .versions
                    .copy_verified(&version.version, &mut io::sink())?
                    .is_none()
                {
                    return Err("publication receipt version is missing".into());
                }
            }
            changes.push(change);
        } else {
            if exists("started")? {
                if prefix_ended || exists("pending")? {
                    return Err("invalid publication intent sequence".into());
                }
                unknown_paths.push(path);
            } else if !exists("pending")? {
                // Missing state is not proof that publication never started.
                unknown_paths.push(path);
            }
            prefix_ended = true;
        }
    }
    if already_recorded {
        let recorded = recording
            .history
            .change_set(recording.workspace, recording.change_set)?;
        if !recorded
            .iter()
            .map(|entry| &entry.change)
            .eq(changes.iter())
        {
            return Err("file history does not match publication acknowledgements".into());
        }
    } else {
        record(recording, &changes)?;
    }
    Ok(Recovery { unknown_paths })
}

impl Reference {
    fn change(&self, root: &WorkspaceRoot) -> Result<FileChange> {
        let key = checked_path(root, &self.path)?;
        if self.before == self.after {
            return Err("publication receipt does not change the version".into());
        }
        let revision = |id: &String| -> Result<FileRevision> {
            if blake3::Hash::from_hex(id).is_err() || id.bytes().any(|b| b.is_ascii_uppercase()) {
                return Err("invalid publication version ID".into());
            }
            Ok(FileRevision {
                path: key.clone(),
                version: FileVersionId::new(id)?,
            })
        };
        Ok(transition(
            self.before.as_ref().map(revision).transpose()?,
            self.after.as_ref().map(revision).transpose()?,
        ))
    }
}

fn checked_path(root: &WorkspaceRoot, raw: &str) -> Result<HistoryPath> {
    let path = SnapshotPath::new(raw)?;
    if agentor_tools::is_private_state(path.as_path()) || path.as_str() != raw {
        return Err("invalid publication history path".into());
    }
    // The current file need not exist or equal the confirmed version: edits
    // after publication must not prevent recording that historical write.
    if root.as_path().canonicalize()? != root.as_path() {
        return Err("publication workspace changed".into());
    }
    Ok(HistoryPath::new(path.as_str())?)
}

fn check_directory(root: &WorkspaceRoot, directory: &Path) -> Result<()> {
    if !directory.starts_with(root.as_path())
        || !directory.symlink_metadata()?.is_dir()
        || directory.canonicalize()? != directory
    {
        return Err("invalid publication receipt directory".into());
    }
    Ok(())
}

fn sync_directory(directory: &Path) -> io::Result<()> {
    #[cfg(unix)]
    fs::File::open(directory)?.sync_all()?;
    #[cfg(not(unix))]
    let _ = directory;
    Ok(())
}

fn text(bytes: &[u8]) -> Result<()> {
    crate::file_history::as_text(bytes)
        .ok_or_else(|| "invalid publication text version".into())
        .map(|_| ())
}

fn transition(before: Option<FileRevision>, after: Option<FileRevision>) -> FileChange {
    match (before, after) {
        (Some(before), Some(after)) => FileChange::Modified { before, after },
        (Some(before), None) => FileChange::Deleted { before },
        (None, Some(after)) => FileChange::Created { after },
        (None, None) => unreachable!("validated transition"),
    }
}

fn record(recording: HistoryRecording<'_>, changes: &[FileChange]) -> Result<Option<ChangeSetId>> {
    if changes.is_empty() {
        return Ok(None);
    }
    recording
        .history
        .record(recording.change_set, recording.workspace, changes)?;
    Ok(Some(recording.change_set.clone()))
}

fn recover_legacy(
    root: &WorkspaceRoot,
    directory: &Path,
    recording: HistoryRecording<'_>,
) -> Result<()> {
    #[derive(Deserialize)]
    struct Legacy {
        path: PathBuf,
        before: Option<Vec<u8>>,
        after: Option<Vec<u8>>,
    }
    // Retain the old serialized receipt guard; new manifests carry no content.
    const LEGACY_LIMIT: u64 = 8 * 1024 * 1024;
    let mut changes = Vec::new();
    let mut paths = std::collections::BTreeSet::new();
    let mut receipts = Vec::new();
    for entry in fs::read_dir(directory)? {
        let path = entry?.path();
        if let Some(index) = path
            .file_name()
            .and_then(|name| name.to_str())
            .and_then(|name| name.strip_suffix(".json"))
            .and_then(|stem| stem.parse::<usize>().ok())
        {
            receipts.push((index, path));
        }
    }
    receipts.sort_unstable_by_key(|(index, _)| *index);
    for (expected, (index, path)) in receipts.into_iter().enumerate() {
        if expected != index
            || path.file_name().and_then(|name| name.to_str()) != Some(&format!("{index}.json"))
        {
            return Err("legacy publication receipts do not form a complete prefix".into());
        }
        match path.symlink_metadata() {
            Ok(meta) if meta.is_file() && meta.len() <= LEGACY_LIMIT => (),
            _ => return Err("invalid legacy publication receipt".into()),
        }
        let mut bytes = Vec::new();
        fs::File::open(path)?
            .take(LEGACY_LIMIT + 1)
            .read_to_end(&mut bytes)?;
        if bytes.len() as u64 > LEGACY_LIMIT {
            return Err("legacy publication receipt too large".into());
        }
        let receipt: Legacy = serde_json::from_slice(&bytes)?;
        let raw = SnapshotPath::new(&receipt.path)?;
        if !paths.insert(raw.clone()) || receipt.before == receipt.after {
            return Err("invalid legacy publication change".into());
        }
        let path = checked_path(root, raw.as_str())?;
        let mut put = |bytes: Vec<u8>| -> Result<FileRevision> {
            text(&bytes)?;
            Ok(FileRevision {
                path: path.clone(),
                version: recording.versions.put(&bytes)?,
            })
        };
        changes.push(transition(
            receipt.before.map(&mut put).transpose()?,
            receipt.after.map(&mut put).transpose()?,
        ));
    }
    record(recording, &changes)?;
    Ok(())
}
