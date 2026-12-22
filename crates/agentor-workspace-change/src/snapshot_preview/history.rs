use std::path::Path;

use agentor_storage::{ChangeSetId, FileHistoryError, FileVersionError};
use agentor_workspace::SnapshotPath;
use thiserror::Error;

use super::{
    PreparedSnapshotTransfer, SnapshotApplyError, SnapshotTransferMode, TransferSnapshots, receipts,
};
use crate::{HistoryOptions, HistoryRecording};

#[derive(Debug)]
pub struct RecoveredPublication {
    pub change_set: ChangeSetId,
    pub confirmed: Vec<SnapshotPath>,
    pub unknown_paths: Vec<SnapshotPath>,
}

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

    /// The path may have been written, but publication could not confirm it.
    pub fn unknown_path(&self) -> Option<&SnapshotPath> {
        let source = match self {
            Self::Apply { source, .. } => source,
            Self::History {
                publication: Err(source),
                ..
            } => source,
            _ => return None,
        };
        match source {
            SnapshotApplyError::Publication {
                outcome_unknown: true,
                path,
                ..
            } => Some(path),
            _ => None,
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
    #[error("cannot record confirmed publication: {0}")]
    Recovery(#[source] Box<dyn std::error::Error>),
}

/// Applies the same authorized transfer as [`super::apply`] and records one
/// change set for only the confirmed modifications, in publication order.
/// The caller supplies a fresh change set ID and the workspace ID for `current`.
/// All versions and receipt metadata are staged before the first destination write.
///
/// On interruption use [`crate::file_history::FileHistory::recover_snapshot_publications`]
/// with the original stores. Recovery never retries a destination write.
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
    let prepare = || -> Result<_, SnapshotApplyError> {
        let pending = snapshots.pending(mode)?;
        super::prepare_modifications(snapshots.current_root.clone(), &pending.differences())
    };
    let plan = prepare().map_err(|source| SnapshotApplyWithHistoryError::Apply {
        source,
        recorded_change_set: None,
    })?;
    publish_prepared(plan, recording)
}

pub(super) fn publish_prepared(
    plan: PreparedSnapshotTransfer,
    recording: HistoryRecording<'_>,
) -> Result<SnapshotApplyWithHistory, SnapshotApplyWithHistoryError> {
    use SnapshotApplyWithHistoryError as Error;
    if plan.edits.is_empty() {
        return Ok(SnapshotApplyWithHistory {
            confirmed: Vec::new(),
            recorded_change_set: None,
        });
    }
    let workspace =
        agentor_tools::Workspace::new(&plan.current_root).map_err(|error| Error::Apply {
            source: SnapshotApplyError::OpenCurrent(error),
            recorded_change_set: None,
        })?;
    let (directory, _lock) =
        receipts::reserve(&plan.current_root, &recording).map_err(Error::Setup)?;
    plan.publish_with_workspace_history(&workspace, || true, recording, &directory)
}

#[cfg(test)]
#[derive(serde::Serialize, serde::Deserialize)]
struct Receipt {
    path: std::path::PathBuf,
    before: Option<Vec<u8>>,
    after: Option<Vec<u8>>,
}

#[cfg(test)]
fn save_receipt(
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::FileHistory;
    use agentor_storage::{FileChange, FileHistoryStore, FileVersionStore, HistoryWorkspaceId};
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
        let workspace = HistoryWorkspaceId::new("project")?;
        let id = ChangeSetId::new(format!("work-item-{}", "a".repeat(64)))?;
        let local = root.as_path().join(".agentor/local");
        std::fs::create_dir_all(&local)?;
        let directory = local.join(format!("{}.receipts", id.as_str()));
        std::fs::rename(receipts, &directory)?;
        // The isolated runner opens the original stores and checks whether the
        // change set is already recorded; this test drives the same recovery
        // entry point with them directly.
        let mut history = FileHistory::open(
            local.join("history.sqlite3"),
            local.join("versions.sqlite3"),
            workspace.clone(),
        )?;
        let recover = |history: &mut FileHistory| {
            let recorded = !FileHistoryStore::read_existing_change_set(
                &local.join("history.sqlite3"),
                &workspace,
                &id,
            )?
            .is_empty();
            super::receipts::recover(&root, &directory, history.recording(&id), recorded)
        };
        recover(&mut history)?;
        recover(&mut history)?;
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
