use std::path::Path;

use agentor_storage::{
    ChangeSetId, FileChange, FileHistoryError, FileRevision, FileVersionError, HistoryPath,
};
use agentor_tools::ConfirmedEdit;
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
    edits: Vec<ConfirmedEdit>,
) -> Result<Option<ChangeSetId>, SnapshotHistoryError> {
    if edits.is_empty() {
        return Ok(None);
    }

    let mut changes = Vec::with_capacity(edits.len());
    for edit in edits {
        let (path, before, after) = edit.into_parts();
        // Use the editor's relative path, with the same slash separators as tool history.
        let parts = path
            .iter()
            .map(|part| part.to_str())
            .collect::<Option<Vec<_>>>()
            .ok_or(SnapshotHistoryError::NonUtf8Path)?;
        let path = HistoryPath::new(parts.join("/")).map_err(SnapshotHistoryError::Path)?;
        changes.push(FileChange::Modified {
            before: FileRevision {
                path: path.clone(),
                version: recording.versions.put(before.as_bytes())?,
            },
            after: FileRevision {
                path,
                version: recording.versions.put(after.as_bytes())?,
            },
        });
    }
    recording
        .history
        .record(recording.change_set, recording.workspace, &changes)
        .map_err(SnapshotHistoryError::Journal)?;
    Ok(Some(recording.change_set.clone()))
}
