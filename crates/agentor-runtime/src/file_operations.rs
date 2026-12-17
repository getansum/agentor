//! Idle-session file operations. Results own their data so presentation never holds the session lock.

use agentor_storage::FileHistoryError;
pub use agentor_storage::{
    ChangeSetId, FileChange, FileRevision, FileVersionId, HistoryCoverage, HistoryPath,
    RecentFileHistory, RecordedFileChange,
};
pub use agentor_workspace::SnapshotPath;
use agentor_workspace::{WorkspaceRoot, WorkspaceRootError};
use thiserror::Error;

pub use crate::file_history::{
    FileHistory, HistoryMutation, LiveCheck, MAX_DETAIL_BYTES, RecordedPathError, RestoreError,
    Reversal, ReversalError, SavedVersions, VersionReadError, as_text, recorded_path,
};
use crate::file_history::{MAX_VERSION_BYTES, check_live};
use crate::{RuntimeError, SessionHandle};

#[derive(Debug)]
pub enum FileComparison {
    Identical,
    BinaryDifference,
    Text { old: String, new: String },
}

#[derive(Debug, Error)]
pub enum FileOperationError {
    #[error(transparent)]
    Session(#[from] RuntimeError),
    #[error("File history is not enabled.")]
    Disabled,
    #[error("Could not read file history for {path}: {source}", path = .path.as_str())]
    Journal {
        path: HistoryPath,
        source: FileHistoryError,
    },
    #[error(transparent)]
    Root(#[from] WorkspaceRootError),
    #[error("workspace root changed")]
    RootChanged,
    #[error(transparent)]
    Version(#[from] VersionReadError),
    #[error(transparent)]
    Restore(#[from] RestoreError),
    #[error(transparent)]
    Reversal(#[from] ReversalError),
}

/// A missing snapshot still leaves enough metadata to describe the proposed undo.
#[derive(Debug)]
pub struct FileUndoPreview {
    pub entry: RecordedFileChange,
    pub details: Result<UndoDetails, VersionReadError>,
}

#[derive(Debug)]
pub struct UndoDetails {
    pub saved: SavedVersions,
    /// Post-change path first, then any path expected to be absent.
    pub checks: Vec<(HistoryPath, LiveCheck)>,
}

impl SessionHandle {
    /// Query journal metadata without reading live files or snapshots.
    pub fn recent_file_history(
        &self,
        path: &HistoryPath,
        limit: u32,
    ) -> Result<RecentFileHistory, FileOperationError> {
        self.with_file_history(false, |history, _, _| {
            history
                .ok_or(FileOperationError::Disabled)?
                .recent_history(path, limit)
                .map_err(|source| FileOperationError::Journal {
                    path: path.clone(),
                    source,
                })
        })?
    }

    /// Compare snapshots recorded for this path, limited to 1 MiB each.
    pub fn compare_file_versions(
        &self,
        path: &HistoryPath,
        old: &FileVersionId,
        new: &FileVersionId,
    ) -> Result<FileComparison, FileOperationError> {
        let (old, new) = self.with_file_history(false, |history, _, _| {
            history
                .ok_or(FileOperationError::Disabled)?
                .load_pair(path, old, new, MAX_VERSION_BYTES)
                .map_err(FileOperationError::Version)
        })??;
        let Some(new) = new.filter(|new| new != &old) else {
            return Ok(FileComparison::Identical);
        };
        let text = |bytes| {
            String::from_utf8(bytes)
                .ok()
                .filter(|text| !text.contains('\0'))
        };
        Ok(match (text(old), text(new)) {
            (Some(old), Some(new)) => FileComparison::Text { old, new },
            _ => FileComparison::BinaryDifference,
        })
    }

    /// Preview the latest change. Live observations are advisory, never write preconditions.
    pub fn preview_file_undo(
        &self,
        path: &HistoryPath,
    ) -> Result<Option<FileUndoPreview>, FileOperationError> {
        self.with_file_history(false, |history, workspace, _| {
            let history = history.ok_or(FileOperationError::Disabled)?;
            let root = WorkspaceRoot::new(workspace.root())?;
            if root.as_path() != workspace.root() {
                return Err(FileOperationError::RootChanged);
            }
            let Some(preview) =
                history
                    .undo_preview(path)
                    .map_err(|source| FileOperationError::Journal {
                        path: path.clone(),
                        source,
                    })?
            else {
                return Ok(None);
            };
            let entry = preview.entry();
            let details = preview.load_versions().map(|saved| {
                let mut checks = Vec::new();
                let after = entry.change.after();
                if let Some(after) = after {
                    checks.push((
                        after.path.clone(),
                        check_live(&root, &after.path, saved.after()),
                    ));
                }
                if let Some(before) = entry
                    .change
                    .before()
                    .filter(|before| after.is_none_or(|after| before.path != after.path))
                {
                    checks.push((before.path.clone(), check_live(&root, &before.path, None)));
                }
                UndoDetails { saved, checks }
            });
            Ok(Some(FileUndoPreview {
                entry: preview.into_entry(),
                details,
            }))
        })?
    }

    /// Restore only if the live file matches `current`. Never retry an after-publication failure.
    pub fn restore_file(
        &self,
        path: &HistoryPath,
        current: &FileVersionId,
        target: &FileVersionId,
    ) -> Result<HistoryMutation, FileOperationError> {
        self.with_file_history(true, |history, workspace, policy| {
            Ok(history
                .ok_or(FileOperationError::Disabled)?
                .restore(workspace, policy, path, current, target)?)
        })?
    }

    /// Selectively undo or redo a modification using this session's workspace and write policy.
    pub fn reverse_file(
        &self,
        reversal: Reversal,
        source: ChangeSetId,
        path: &SnapshotPath,
    ) -> Result<HistoryMutation, FileOperationError> {
        self.with_file_history(true, |history, workspace, policy| {
            Ok(history
                .ok_or(FileOperationError::Disabled)?
                .reverse(reversal, workspace, policy, source, path)?)
        })?
    }
}
