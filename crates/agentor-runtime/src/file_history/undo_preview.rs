use std::fs;

use agentor_storage::{FileHistoryError, FileRevision, HistoryPath, RecordedFileChange};
use agentor_workspace::{
    SnapshotCaptureError, SnapshotChange, SnapshotPath, SnapshotPlan, WorkspaceRoot,
};

use super::{FileHistory, MAX_VERSION_BYTES, VersionReadError};

/// Bound the content retained for a detailed preview of a live conflict.
pub const MAX_DETAIL_BYTES: usize = 128 * 1024;

/// Verified snapshots for one change; equal version IDs share one buffer.
#[derive(Debug)]
pub struct SavedVersions {
    before: Option<Vec<u8>>,
    distinct_after: Option<Vec<u8>>,
    has_after: bool,
}

impl SavedVersions {
    pub fn before(&self) -> Option<&[u8]> {
        self.before.as_deref()
    }

    pub fn after(&self) -> Option<&[u8]> {
        if self.has_after {
            self.distinct_after.as_deref().or(self.before())
        } else {
            None
        }
    }
}

/// The newest journal row for a path, with lazy access to its saved revisions.
pub struct UndoPreview<'a> {
    history: &'a FileHistory,
    entry: RecordedFileChange,
}

impl UndoPreview<'_> {
    pub fn entry(&self) -> &RecordedFileChange {
        &self.entry
    }

    pub(crate) fn into_entry(self) -> RecordedFileChange {
        self.entry
    }

    /// Load up to 1 MiB per saved revision associated with this journal row.
    pub fn load_versions(&self) -> Result<SavedVersions, VersionReadError> {
        let before = self.entry.change.before();
        let after = self.entry.change.after();
        let before_bytes = before
            .map(|revision| {
                self.history
                    .load_version("Before", &revision.version, MAX_VERSION_BYTES)
            })
            .transpose()?;
        let after_bytes = after
            .filter(|after| before.is_none_or(|before| before.version != after.version))
            .map(|revision| {
                self.history
                    .load_version("After", &revision.version, MAX_VERSION_BYTES)
            })
            .transpose()?;
        Ok(SavedVersions {
            before: before_bytes,
            distinct_after: after_bytes,
            has_after: after.is_some(),
        })
    }
}

impl FileHistory {
    /// Continue a bounded preview of a saved revision using a byte offset.
    /// Validates membership and verifies the full hash before returning any bytes.
    pub fn version_preview_page(
        &self,
        revision: &FileRevision,
        offset: usize,
    ) -> Result<(Vec<u8>, Option<usize>), VersionReadError> {
        let side = "Preview";
        let (recorded, _) = self
            .journal
            .contains_versions(
                &self.workspace,
                &revision.path,
                &revision.version,
                &revision.version,
            )
            .map_err(VersionReadError::Journal)?;
        if !recorded {
            return Err(VersionReadError::NotRecorded { side });
        }
        self.versions
            .load_page(&revision.version, offset, MAX_VERSION_BYTES)
            .map_err(|source| VersionReadError::Load { side, source })?
            .ok_or(VersionReadError::Missing { side })
    }

    /// Look up the newest recorded change for a path without reading its snapshots.
    pub fn undo_preview(
        &self,
        path: &HistoryPath,
    ) -> Result<Option<UndoPreview<'_>>, FileHistoryError> {
        let mut recent = self.recent_history(path, 1)?;
        Ok(recent.entries.pop().map(|entry| UndoPreview {
            history: self,
            entry,
        }))
    }
}

#[derive(Debug)]
pub enum LiveCheck {
    Matches,
    Conflict(&'static str),
    DifferentContents(Option<Vec<u8>>),
    Unverified(String),
}

/// Observe one live path relative to a saved state. This is advisory and does
/// not provide a write precondition. `None` means the path is expected absent.
pub fn check_live(root: &WorkspaceRoot, path: &HistoryPath, expected: Option<&[u8]>) -> LiveCheck {
    let path = match SnapshotPath::new(path.as_str()) {
        Ok(path) => path,
        Err(error) => return LiveCheck::Unverified(error.to_string()),
    };
    // Accept modest size differences to show a diff. Any content establishes occupancy.
    let limit = expected.map_or(0, |bytes| bytes.len().max(MAX_DETAIL_BYTES));
    let plan = match SnapshotPlan::capture(root, [path.clone()], limit) {
        Ok(plan) => plan,
        Err(SnapshotCaptureError::TooLarge { .. }) if expected.is_none() => {
            return LiveCheck::Conflict("expected an absent path, but it is occupied.");
        }
        Err(SnapshotCaptureError::TooLarge { .. }) => return LiveCheck::DifferentContents(None),
        Err(SnapshotCaptureError::NotRegularFile { .. }) => {
            return LiveCheck::Conflict(
                "the path is occupied by something other than a regular file.",
            );
        }
        Err(error) => return LiveCheck::Unverified(error.to_string()),
    };
    match (&plan.entries()[0].change, expected) {
        (SnapshotChange::Contents(_), None) => {
            LiveCheck::Conflict("expected an absent path, but it is occupied.")
        }
        (SnapshotChange::Contents(bytes), Some(expected)) if bytes.as_slice() == expected => {
            LiveCheck::Matches
        }
        (SnapshotChange::Contents(bytes), Some(_)) => {
            LiveCheck::DifferentContents((bytes.len() <= MAX_DETAIL_BYTES).then(|| bytes.clone()))
        }
        (SnapshotChange::Delete, Some(_)) => {
            LiveCheck::Conflict("the recorded file is now missing.")
        }
        (SnapshotChange::Delete, None) => {
            // Capture also reports absence when an ancestor is missing. A file can only
            // be restored here if its parent already exists.
            let parent = path
                .as_str()
                .rsplit_once('/')
                .map_or("", |(parent, _)| parent);
            match fs::symlink_metadata(root.as_path().join(parent)) {
                Ok(metadata) if metadata.is_dir() => LiveCheck::Matches,
                Ok(_) => LiveCheck::Unverified("the restore parent is not a directory.".into()),
                Err(error) => {
                    LiveCheck::Unverified(format!("cannot inspect the restore parent: {error}"))
                }
            }
        }
    }
}
