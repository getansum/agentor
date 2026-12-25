//! Durable publication intent and acknowledgements. Recovery never writes to the worktree.
use std::{
    error::Error,
    fs,
    io::{self, Read, Write},
    path::{Path, PathBuf},
};

use agentor_storage::project_local::ensure_directory;
use agentor_storage::{
    ChangeSetId, FileChange, FileHistoryError, FileRevision, FileVersionId, HistoryPath,
    HistoryWorkspaceId,
};
use agentor_workspace::{SnapshotDifference, SnapshotPath, SnapshotTransition};
use serde::{Deserialize, Serialize};

use crate::file_history::FileHistory;
use agentor_workspace::WorkspaceRoot;

use crate::HistoryRecording;

type Result<T> = std::result::Result<T, Box<dyn Error>>;

/// The project-local directory holding history, versions and publication receipts.
pub fn local_path(root: &WorkspaceRoot) -> PathBuf {
    root.as_path().join(".agentor/local")
}

pub struct PublicationLock(fs::File);

impl Drop for PublicationLock {
    fn drop(&mut self) {
        // A concurrently forked child can still hold a copy of this descriptor
        // until exec. Release the lock explicitly rather than relying on close.
        if self.0.unlock().is_err() {
            agentor_diagnostics::warn!(event = "publication_unlock_failed");
        }
    }
}

/// Exclusive lock shared by every writer of project history and publication receipts.
pub fn publication_lock(local: &Path) -> Result<PublicationLock> {
    if local.canonicalize()? != local {
        return Err(io::Error::other("project data directory changed").into());
    }
    let path = local.join("isolated-publication.lock");
    match path.symlink_metadata() {
        Ok(metadata) if !metadata.is_file() => {
            return Err(io::Error::other("expected a regular publication lock file").into());
        }
        Ok(_) => (),
        Err(error) if error.kind() == io::ErrorKind::NotFound => (),
        Err(error) => return Err(error.into()),
    }
    let file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)?;
    file.try_lock().map_err(io::Error::from)?;
    Ok(PublicationLock(file))
}

fn standalone(root: &WorkspaceRoot, workspace: &HistoryWorkspaceId) -> PathBuf {
    root.as_path().join(".agentor/local").join(format!(
        "snapshots-{}",
        blake3::hash(workspace.as_str().as_bytes())
    ))
}

fn key(id: &ChangeSetId) -> String {
    blake3::hash(id.as_str().as_bytes()).to_string()
}

pub(super) fn reserve(
    root: &WorkspaceRoot,
    recording: &HistoryRecording<'_>,
) -> Result<(PathBuf, impl Drop + use<>)> {
    let project = root.as_path().join(".agentor");
    let local = project.join("local");
    let parent = standalone(root, recording.workspace);
    for directory in [&project, &local, &parent] {
        ensure_directory(directory)?;
        sync_directory(directory.parent().ok_or("invalid receipt parent")?)?;
    }
    let lock = publication_lock(&local)?;
    if recording
        .history
        .change_set_origin(recording.workspace, recording.change_set)?
        .is_some()
    {
        return Err(FileHistoryError::DuplicateChangeSet.into());
    }
    let directory = parent.join(key(recording.change_set));
    fs::create_dir(&directory)?;
    sync_directory(&parent)?;
    Ok((directory, lock))
}

pub fn recover_standalone(
    root: &WorkspaceRoot,
    workspace: &HistoryWorkspaceId,
    history: &mut FileHistory,
) -> Result<Vec<super::history::RecoveredPublication>> {
    let parent = standalone(root, workspace);
    match parent.symlink_metadata() {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        result => {
            result?;
        }
    }
    check_directory(root, &parent)?;
    let _lock = publication_lock(&local_path(root))?;
    let mut results = Vec::new();
    for entry in fs::read_dir(parent)? {
        let directory = entry?.path();
        check_directory(root, &directory)?;
        let path = directory.join("manifest.json");
        match path.symlink_metadata() {
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                pending_without_manifest(&directory)?;
                continue;
            }
            Ok(meta) if meta.is_file() => (),
            _ => return Err("invalid publication manifest".into()),
        }
        let manifest: Manifest =
            serde_json::from_reader(io::BufReader::new(fs::File::open(path)?))?;
        let id = ChangeSetId::new(&manifest.change_set)?;
        if directory.file_name() != Some(key(&id).as_ref()) {
            return Err("publication receipt directory does not match change set".into());
        }
        let recording = history.recording(&id);
        let recorded = recording
            .history
            .change_set_origin(workspace, &id)?
            .is_some();
        let recovery = recover_manifest(root, &directory, recording, recorded, manifest)?;
        results.push(super::history::RecoveredPublication {
            change_set: id,
            confirmed: recovery.confirmed,
            unknown_paths: recovery.unknown_paths,
        });
    }
    Ok(results)
}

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
        // Allocate recovery metadata before the first workspace write. Rename
        // markers in place; confirmation failure must not erase the intent.
        for index in 0..changes.len() {
            fs::File::create_new(directory.join(format!("{index}.pending")))?.sync_all()?;
        }
        let mut file = tempfile::NamedTempFile::new_in(directory)?;
        serde_json::to_writer(&mut file, &manifest)?;
        file.flush()?;
        file.as_file().sync_all()?;
        file.persist_noclobber(directory.join("manifest.json"))?;
        sync_directory(directory)?;
        Ok(Self { directory, changes })
    }

    pub(super) fn start(&self, index: usize) -> io::Result<()> {
        self.advance(index, "pending", "started")
    }

    pub(super) fn confirm(&self, index: usize) -> io::Result<()> {
        self.advance(index, "started", "confirmed")
    }

    /// A rename can succeed before a directory sync fails. In that case a
    /// shorter SQLite prefix would permanently contradict the visible marker.
    pub(super) fn still_started(&self, index: usize) -> bool {
        self.directory
            .join(format!("{index}.started"))
            .symlink_metadata()
            .is_ok_and(|meta| meta.is_file())
    }

    pub(super) fn rejected(&self, index: usize) -> io::Result<()> {
        self.advance(index, "started", "pending")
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
    ) -> std::result::Result<Option<ChangeSetId>, FileHistoryError> {
        record(recording, &self.changes[..count])
    }
}

#[derive(Default)]
pub struct Recovery {
    pub confirmed: Vec<SnapshotPath>,
    pub unknown_paths: Vec<SnapshotPath>,
}

pub fn recover(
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
            let has_pending = pending_without_manifest(directory)?;
            if has_pending && already_recorded {
                return Err(
                    "publication manifest is missing; recorded history cannot be reconciled".into(),
                );
            }
            if !has_pending && !already_recorded {
                recover_legacy(root, directory, recording)?;
            }
            return Ok(Recovery::default());
        }
        Err(error) => return Err(error.into()),
    }
    let manifest: Manifest =
        serde_json::from_reader(io::BufReader::new(fs::File::open(manifest_path)?))?;
    recover_manifest(root, directory, recording, already_recorded, manifest)
}

/// Setup allocates pending markers before installing the manifest. A started
/// or confirmed write without its manifest is corruption, not failed setup.
fn pending_without_manifest(directory: &Path) -> Result<bool> {
    let mut pending = false;
    let mut legacy = false;
    for entry in fs::read_dir(directory)? {
        let name = entry?.file_name();
        let path = Path::new(&name);
        match path.extension().and_then(|ext| ext.to_str()) {
            Some("started" | "confirmed") => {
                return Err(
                    "publication manifest is missing; marker paths cannot be reconciled".into(),
                );
            }
            Some("pending") => pending = true,
            Some("json")
                if path
                    .file_stem()
                    .and_then(|stem| stem.to_str()?.parse::<usize>().ok())
                    .is_some() =>
            {
                legacy = true;
            }
            _ => (),
        }
    }
    if pending && legacy {
        return Err("mixed legacy and pending publication receipts without a manifest".into());
    }
    Ok(pending)
}

fn recover_manifest(
    root: &WorkspaceRoot,
    directory: &Path,
    recording: HistoryRecording<'_>,
    already_recorded: bool,
    manifest: Manifest,
) -> Result<Recovery> {
    if manifest.root != root.as_path()
        || manifest.workspace != recording.workspace.as_str()
        || manifest.change_set != recording.change_set.as_str()
    {
        return Err("publication manifest belongs to a different workspace or change set".into());
    }
    // A truncated (but still parseable) manifest must not hide a later write.
    for entry in fs::read_dir(directory)? {
        let name = entry?.file_name();
        let Some((index, "started" | "confirmed" | "pending")) =
            name.to_str().and_then(|name| name.rsplit_once('.'))
        else {
            continue;
        };
        let number = index.parse::<usize>()?;
        if number >= manifest.changes.len() || number.to_string() != index {
            return Err("publication marker outside the manifest".into());
        }
    }
    let mut changes = Vec::new();
    let mut confirmed = Vec::new();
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
            confirmed.push(path);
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
    Ok(Recovery {
        confirmed,
        unknown_paths,
    })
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

pub(super) fn sync_directory(directory: &Path) -> io::Result<()> {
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

fn record(
    recording: HistoryRecording<'_>,
    changes: &[FileChange],
) -> std::result::Result<Option<ChangeSetId>, FileHistoryError> {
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
