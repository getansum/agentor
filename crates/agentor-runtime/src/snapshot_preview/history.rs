use std::path::Path;

use agentor_storage::{
    ChangeSetId, FileChange, FileHistoryError, FileRevision, FileVersionError, HistoryPath,
};
use agentor_workspace::SnapshotPath;
use thiserror::Error;

use super::{Publication, SnapshotApplyError, SnapshotTransferMode, TransferSnapshots};
use crate::{application::HistoryOptions, tools::HistoryRecording};

#[derive(Debug)]
pub struct SnapshotApplyWithHistory {
    pub confirmed: Vec<SnapshotPath>,
    /// `None` when there were no new modifications.
    pub recorded_change_set: Option<ChangeSetId>,
}

#[derive(Debug, Error)]
pub enum SnapshotApplyWithHistoryError {
    #[error(transparent)]
    Setup(Box<dyn std::error::Error>),
    #[error("{source}")]
    Apply {
        #[source]
        source: SnapshotApplyError,
        /// The change set for a confirmed prefix, if any.
        recorded_change_set: Option<ChangeSetId>,
    },
    #[error(
        "snapshot file changes were published, but history for {change_set:?} failed: {source}"
    )]
    History {
        /// The attempted change set ID. This call did not append a change set.
        change_set: ChangeSetId,
        /// The original publication result, including the confirmed prefix and
        /// stop reason if publication itself also failed.
        publication: Result<Vec<SnapshotPath>, SnapshotApplyError>,
        #[source]
        source: Box<SnapshotHistoryError>,
    },
}

impl SnapshotApplyWithHistoryError {
    /// Confirmed writes remain in place even if the journal append failed.
    pub fn confirmed(&self) -> &[SnapshotPath] {
        match self {
            Self::Setup(_) => &[],
            Self::History {
                publication: Ok(paths),
                ..
            } => paths,
            Self::Apply { source, .. }
            | Self::History {
                publication: Err(source),
                ..
            } => match source {
                SnapshotApplyError::Publication { confirmed, .. } => confirmed,
                _ => &[],
            },
        }
    }

    pub fn recorded_change_set(&self) -> Option<&ChangeSetId> {
        match self {
            Self::Apply {
                recorded_change_set,
                ..
            } => recorded_change_set.as_ref(),
            _ => None,
        }
    }

    /// An additional stop reason when both publication and history failed.
    pub fn publication_stop(&self) -> Option<&SnapshotApplyError> {
        match self {
            Self::History {
                publication: Err(stop),
                ..
            } => Some(stop),
            _ => None,
        }
    }
}

/// Open optional history and allocate its operation ID before publishing any changes.
/// Without history, the same publication and confirmed-prefix semantics apply.
pub fn apply_configured(
    base: &Path,
    proposed: &Path,
    current: &Path,
    paths: Vec<SnapshotPath>,
    mode: SnapshotTransferMode,
    options: Option<HistoryOptions>,
) -> Result<SnapshotApplyWithHistory, SnapshotApplyWithHistoryError> {
    let Some(options) = options else {
        return super::apply(base, proposed, current, paths, mode)
            .map(|confirmed| SnapshotApplyWithHistory {
                confirmed,
                recorded_change_set: None,
            })
            .map_err(|source| SnapshotApplyWithHistoryError::Apply {
                source,
                recorded_change_set: None,
            });
    };
    let mut history = options
        .open()
        .map_err(SnapshotApplyWithHistoryError::Setup)?;
    let id = history
        .next_change_set_id()
        .map_err(SnapshotApplyWithHistoryError::Setup)?;
    apply_with_history(base, proposed, current, paths, mode, history.recording(&id))
}

#[derive(Debug, Error)]
pub enum SnapshotHistoryError {
    #[error("confirmed snapshot file path is not UTF-8")]
    NonUtf8Path,
    #[error("cannot encode the confirmed snapshot file path: {0}")]
    Path(#[source] FileHistoryError),
    #[error("cannot save snapshot file versions: {0}")]
    Versions(#[from] FileVersionError),
    #[error("cannot append the snapshot change set: {0}")]
    Journal(#[source] FileHistoryError),
}

/// Applies the same authorized transfer as [`super::apply`] and records one
/// change set for only the confirmed modifications, in publication order.
/// The caller supplies a fresh change set ID and the workspace ID for `current`.
/// No confirmation means neither store is written.
///
/// File publication, version storage, and journal append are separate. The
/// journal is appended atomically after all its versions have been saved.
/// Failure can leave files and unreferenced version blobs in place. Reapplying
/// uses fresh snapshots and will not retroactively journal already applied
/// changes. Serialize calls if journal order must match publication order.
pub fn apply_with_history(
    base: &Path,
    proposed: &Path,
    current: &Path,
    paths: Vec<SnapshotPath>,
    mode: SnapshotTransferMode,
    recording: HistoryRecording<'_>,
) -> Result<SnapshotApplyWithHistory, SnapshotApplyWithHistoryError> {
    let snapshots =
        TransferSnapshots::capture(base, proposed, current, &paths).map_err(|error| {
            SnapshotApplyWithHistoryError::Apply {
                source: error.into(),
                recorded_change_set: None,
            }
        })?;
    publish(&snapshots, mode, recording)
}

pub(super) fn publish(
    snapshots: &TransferSnapshots,
    mode: SnapshotTransferMode,
    recording: HistoryRecording<'_>,
) -> Result<SnapshotApplyWithHistory, SnapshotApplyWithHistoryError> {
    record_publication(snapshots.publish(mode), recording)
}

pub(super) fn record_publication(
    publication: Result<Publication, SnapshotApplyError>,
    recording: HistoryRecording<'_>,
) -> Result<SnapshotApplyWithHistory, SnapshotApplyWithHistoryError> {
    let mut publication = publication.map_err(|source| SnapshotApplyWithHistoryError::Apply {
        source,
        recorded_change_set: None,
    })?;
    let change_set = recording.change_set;
    let history_result = record(recording, std::mem::take(&mut publication.edits));
    let publication = publication.into_result();
    let recorded_change_set = match history_result {
        Ok(recorded) => recorded,
        Err(source) => {
            return Err(SnapshotApplyWithHistoryError::History {
                change_set: change_set.clone(),
                publication,
                source: Box::new(source),
            });
        }
    };
    match (publication, recorded_change_set) {
        (Ok(confirmed), recorded_change_set) => Ok(SnapshotApplyWithHistory {
            confirmed,
            recorded_change_set,
        }),
        (Err(source), recorded_change_set) => Err(SnapshotApplyWithHistoryError::Apply {
            source,
            recorded_change_set,
        }),
    }
}

fn record(
    recording: HistoryRecording<'_>,
    edits: Vec<super::PublishedEdit>,
) -> Result<Option<ChangeSetId>, SnapshotHistoryError> {
    let receipts = edits
        .into_iter()
        .map(|edit| {
            use super::PublishedEdit;
            let (path, before, after) = match edit {
                PublishedEdit::Modified(edit) => {
                    let (path, before, after) = edit.into_parts();
                    (path, Some(before.into_bytes()), Some(after.into_bytes()))
                }
                PublishedEdit::Created(path, after) => {
                    (path.as_path().to_owned(), None, Some(after))
                }
                PublishedEdit::Deleted(path, before) => {
                    (path.as_path().to_owned(), Some(before), None)
                }
            };
            Receipt {
                path,
                before,
                after,
            }
        })
        .collect();
    record_receipts(recording, receipts)
}

#[derive(serde::Serialize, serde::Deserialize)]
struct Receipt {
    path: std::path::PathBuf,
    before: Option<Vec<u8>>,
    after: Option<Vec<u8>>,
}

pub(super) fn save_receipt(
    directory: &Path,
    sequence: usize,
    edit: agentor_workspace::SnapshotDifference<'_>,
) -> std::io::Result<()> {
    use agentor_workspace::SnapshotTransition::*;
    use std::io::Write;
    let (before, after) = match edit.transition {
        Modify { before, after } => (Some(before), Some(after)),
        Create { after } => (None, Some(after)),
        Delete { before } => (Some(before), None),
    };
    let mut file = tempfile::NamedTempFile::new_in(directory)?;
    serde_json::to_writer(
        &mut file,
        &Receipt {
            path: edit.path.as_path().to_owned(),
            before: before.map(<[u8]>::to_vec),
            after: after.map(<[u8]>::to_vec),
        },
    )?;
    file.flush()?;
    file.as_file().sync_all()?;
    file.persist_noclobber(directory.join(format!("{sequence}.json")))?;
    #[cfg(unix)]
    std::fs::File::open(directory)?.sync_all()?;
    Ok(())
}

pub(crate) fn recover_receipts(
    directory: &Path,
    recording: HistoryRecording<'_>,
) -> Result<(), Box<dyn std::error::Error>> {
    use std::{fs, io::Read};
    if !directory.symlink_metadata()?.is_dir() || directory.canonicalize()? != directory {
        return Err("invalid publication receipt directory".into());
    }
    let mut receipts = Vec::new();
    // The committed prefix ends at the first missing receipt. Use the actual
    // directory size as an upper bound, even for a large multi-file change.
    let count =
        fs::read_dir(directory)?.try_fold(0usize, |count, entry| entry.map(|_| count + 1))?;
    for sequence in 0..count {
        let path = directory.join(format!("{sequence}.json"));
        match path.symlink_metadata() {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => break,
            Ok(meta) if meta.is_file() && meta.len() <= 8 * 1024 * 1024 => (),
            _ => return Err("invalid publication receipt".into()),
        }
        let mut bytes = Vec::new();
        fs::File::open(path)?
            .take(8 * 1024 * 1024 + 1)
            .read_to_end(&mut bytes)?;
        if bytes.len() > 8 * 1024 * 1024 {
            return Err("publication receipt too large".into());
        }
        let receipt: Receipt = serde_json::from_slice(&bytes)?;
        agentor_workspace::SnapshotPath::new(&receipt.path)?;
        if receipt.before == receipt.after
            || receipt
                .before
                .iter()
                .chain(&receipt.after)
                .any(|bytes| bytes.len() > crate::file_history::MAX_EDIT_BYTES)
        {
            return Err("invalid publication receipt versions".into());
        }
        receipts.push(receipt);
    }
    record_receipts(recording, receipts)?;
    Ok(())
}

fn record_receipts(
    recording: HistoryRecording<'_>,
    receipts: Vec<Receipt>,
) -> Result<Option<ChangeSetId>, SnapshotHistoryError> {
    if receipts.is_empty() {
        return Ok(None);
    }
    let mut changes = Vec::with_capacity(receipts.len());
    for Receipt {
        path,
        before,
        after,
    } in receipts
    {
        // Use the editor's relative path, with the same slash separators as tool history.
        let parts = path
            .iter()
            .map(|part| part.to_str())
            .collect::<Option<Vec<_>>>()
            .ok_or(SnapshotHistoryError::NonUtf8Path)?;
        let path = HistoryPath::new(parts.join("/")).map_err(SnapshotHistoryError::Path)?;
        let mut revision = |bytes: &[u8]| -> Result<_, FileVersionError> {
            Ok(FileRevision {
                path: path.clone(),
                version: recording.versions.put(bytes)?,
            })
        };
        changes.push(match (before, after) {
            (Some(before), Some(after)) => FileChange::Modified {
                before: revision(&before)?,
                after: revision(&after)?,
            },
            (None, Some(after)) => FileChange::Created {
                after: revision(&after)?,
            },
            (Some(before), None) => FileChange::Deleted {
                before: revision(&before)?,
            },
            (None, None) => unreachable!("empty edit"),
        });
    }
    recording
        .history
        .record(recording.change_set, recording.workspace, &changes)
        .map_err(SnapshotHistoryError::Journal)?;
    Ok(Some(recording.change_set.clone()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use agentor_storage::{FileHistoryStore, FileVersionStore, HistoryWorkspaceId};
    use agentor_workspace::{SnapshotDifference, SnapshotTransition};

    #[test]
    fn recovers_only_acknowledged_prefix_without_replaying_writes()
    -> Result<(), Box<dyn std::error::Error>> {
        let temp = tempfile::tempdir()?;
        let root = agentor_workspace::WorkspaceRoot::new(temp.path())?;
        let source = root.as_path().join("file");
        let receipts = root.as_path().join("receipts");
        std::fs::create_dir(&receipts)?;
        let path = SnapshotPath::new("file")?;
        save_receipt(
            &receipts,
            0,
            SnapshotDifference {
                path: &path,
                transition: SnapshotTransition::Modify {
                    before: b"old",
                    after: b"published",
                },
            },
        )?;
        // An unfinished receipt is not authoritative. A subsequent IDE change
        // must not affect recovery or be overwritten by it.
        std::fs::write(receipts.join(".tmp-partial"), "incomplete")?;
        std::fs::write(&source, "IDE")?;
        let history_path = root.as_path().join("history.sqlite3");
        let workspace = HistoryWorkspaceId::new("project")?;
        let id = ChangeSetId::new(format!("work-item-{}", "a".repeat(64)))?;
        let local = root.as_path().join(".agentor/local");
        std::fs::create_dir_all(&local)?;
        std::fs::rename(receipts, local.join(format!("{}.receipts", id.as_str())))?;
        crate::isolated::recover_publication(&root, &id)?;
        crate::isolated::recover_publication(&root, &id)?;
        assert!(!history_path.exists());
        let changes = FileHistoryStore::read_existing_change_set(
            &local.join("history.sqlite3"),
            &workspace,
            &id,
        )?;
        let [change] = changes.as_slice() else {
            return Err("expected one recovered change".into());
        };
        let FileChange::Modified { before, after } = &change.change else {
            return Err("expected a modification".into());
        };
        let versions = FileVersionStore::open(local.join("versions.sqlite3"))?;
        assert_eq!(
            versions.load(&before.version)?.as_deref(),
            Some(b"old".as_slice())
        );
        assert_eq!(
            versions.load(&after.version)?.as_deref(),
            Some(b"published".as_slice())
        );
        assert_eq!(std::fs::read_to_string(source)?, "IDE");
        Ok(())
    }
}
