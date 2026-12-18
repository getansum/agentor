//! Workspace-scoped file history and version-backed file operations.

use std::{
    error::Error,
    io,
    path::{Component, Path},
};

use agentor_model::ToolCall;
use agentor_storage::{
    ChangeSetId, FileHistoryError, FileHistoryStore, FileVersionError, FileVersionId,
    FileVersionStore, HistoryPath, HistoryWorkspaceId, RecentFileHistory,
};
use thiserror::Error;

use crate::tools::{Dispatcher, HistoryDispatchError, HistoryRecording, ToolOutput};

mod restore;
mod reversal;
mod undo_preview;

pub use restore::RestoreError;
pub use reversal::{Reversal, ReversalError};
pub use undo_preview::{LiveCheck, MAX_DETAIL_BYTES, SavedVersions, UndoPreview, check_live};

#[cfg(test)]
pub(crate) const MAX_EDIT_BYTES: usize = 128 * 1024;
pub(crate) const MAX_VERSION_BYTES: usize = 1024 * 1024;

/// The result of a successful history-backed edit.
#[derive(Debug, PartialEq, Eq)]
pub enum HistoryMutation {
    Unchanged,
    Applied(ChangeSetId),
}

/// Failure to find or load a version referenced by file history.
#[derive(Debug, Error)]
pub enum VersionReadError {
    #[error("Could not read file history: {0}")]
    Journal(#[source] FileHistoryError),
    #[error("{side} version is not recorded for this path in this workspace.")]
    NotRecorded { side: &'static str },
    #[error("{side} version is recorded, but its snapshot is missing.")]
    Missing { side: &'static str },
    #[error("Could not load {side} version: {source}")]
    Load {
        side: &'static str,
        source: FileVersionError,
    },
}

/// Owns the stores and assigns operation IDs independently of model tool call IDs.
pub struct FileHistory {
    journal: FileHistoryStore,
    versions: FileVersionStore,
    workspace: HistoryWorkspaceId,
    operation_prefix: u128,
    next_operation: u64,
}

impl FileHistory {
    /// Reconcile standalone snapshot receipts against the original history and
    /// version databases. Only acknowledged writes enter Undo history. This
    /// never applies a file change, even when a started write remains unknown.
    pub fn recover_snapshot_publications(
        &mut self,
        root: &crate::WorkspaceRoot,
    ) -> Result<Vec<crate::snapshot_preview::history::RecoveredPublication>, Box<dyn Error>> {
        crate::snapshot_preview::recover_standalone(root, &self.workspace.clone(), self)
    }

    pub fn open(
        journal_database: impl AsRef<Path>,
        version_database: impl AsRef<Path>,
        workspace: HistoryWorkspaceId,
    ) -> Result<Self, Box<dyn Error>> {
        let mut bytes = [0; 16];
        getrandom::fill(&mut bytes).map_err(|error| io::Error::other(error.to_string()))?;
        Ok(Self {
            journal: FileHistoryStore::open(journal_database)?,
            versions: FileVersionStore::open(version_database)?,
            workspace,
            operation_prefix: u128::from_be_bytes(bytes),
            next_operation: 0,
        })
    }

    /// Borrow the stores for publication tracked under the supplied operation ID.
    pub(crate) fn recording<'a>(&'a mut self, change_set: &'a ChangeSetId) -> HistoryRecording<'a> {
        HistoryRecording {
            history: &mut self.journal,
            versions: &mut self.versions,
            workspace: &self.workspace,
            change_set,
        }
    }

    pub fn next_change_set_id(&mut self) -> Result<ChangeSetId, Box<dyn Error>> {
        let sequence = self.next_operation;
        self.next_operation = sequence
            .checked_add(1)
            .ok_or_else(|| io::Error::other("file history operation ID limit reached"))?;
        Ok(ChangeSetId::new(format!(
            "{:032x}-{sequence:016x}",
            self.operation_prefix
        ))?)
    }

    /// Read journal metadata by recorded path without accessing snapshots or live files.
    pub fn recent_history(
        &self,
        path: &HistoryPath,
        limit: u32,
    ) -> Result<RecentFileHistory, FileHistoryError> {
        self.journal.recent_history(&self.workspace, path, limit)
    }

    /// Verify both versions belong to this path and workspace, then load their snapshots.
    /// An absent second buffer means both references name the same verified snapshot.
    pub fn load_pair(
        &self,
        path: &HistoryPath,
        old: &FileVersionId,
        new: &FileVersionId,
        max_bytes: usize,
    ) -> Result<(Vec<u8>, Option<Vec<u8>>), VersionReadError> {
        let (old_recorded, new_recorded) = self
            .journal
            .contains_versions(&self.workspace, path, old, new)
            .map_err(VersionReadError::Journal)?;
        for (side, recorded) in [("Old", old_recorded), ("New", new_recorded)] {
            if !recorded {
                return Err(VersionReadError::NotRecorded { side });
            }
        }

        let old_bytes = self.load_version("Old", old, max_bytes)?;
        let new_bytes = (old != new)
            .then(|| self.load_version("New", new, max_bytes))
            .transpose()?;
        Ok((old_bytes, new_bytes))
    }

    fn load_version(
        &self,
        side: &'static str,
        version: &FileVersionId,
        max_bytes: usize,
    ) -> Result<Vec<u8>, VersionReadError> {
        self.versions
            .load_limited(version, max_bytes)
            .map_err(|source| VersionReadError::Load { side, source })?
            .ok_or(VersionReadError::Missing { side })
    }
}

/// Dispatch once, preserving the distinction between a dispatch failure and a
/// history failure after confirmed publication. Do not retry the latter write.
pub(crate) async fn dispatch(
    history: Option<&mut FileHistory>,
    dispatcher: &mut Dispatcher,
    call: &ToolCall,
    observe: impl FnMut(&mut [agentor_tools::builtin::FileMutation]),
) -> Result<ToolOutput, HistoryDispatchError> {
    let Some(history) = history else {
        return dispatcher.invoke_observed(call, None, observe).await;
    };
    if let Some(result) = dispatcher.history_tool(history, call)? {
        return Ok(result);
    }
    let change_set = history
        .next_change_set_id()
        .map_err(HistoryDispatchError::BeforePublication)?;
    dispatcher
        .invoke_observed(call, Some(history.recording(&change_set)), observe)
        .await
}

#[derive(Debug, Error)]
pub enum RecordedPathError {
    #[error("Expected a workspace-relative recorded file path without '..'.")]
    NotRelativeFile,
    #[error(transparent)]
    InvalidKey(#[from] FileHistoryError),
}

/// Match the editor's relative-path spelling lexically, without resolving links.
pub fn recorded_path(argument: &str) -> Result<HistoryPath, RecordedPathError> {
    let separator = |character| character == '/' || (cfg!(windows) && character == '\\');
    if matches!(argument.rsplit(separator).next(), Some("" | "." | "..")) {
        return Err(RecordedPathError::NotRelativeFile);
    }
    let mut parts = Vec::new();
    for component in Path::new(argument).components() {
        match component {
            Component::CurDir => {}
            Component::Normal(part) => {
                parts.push(part.to_str().ok_or(RecordedPathError::NotRelativeFile)?);
            }
            _ => return Err(RecordedPathError::NotRelativeFile),
        }
    }
    Ok(HistoryPath::new(parts.join("/"))?)
}

/// Return text only for UTF-8 data without embedded NULs.
pub fn as_text(bytes: &[u8]) -> Option<&str> {
    let text = std::str::from_utf8(bytes).ok()?;
    (!text.contains('\0')).then_some(text)
}
