use agentor_core::{PermissionAction, PermissionDecision, PermissionPolicy};
use agentor_storage::{
    ChangeSetId, FileChange, FileHistoryError, FileRevision, FileVersionId, HistoryPath,
};
use agentor_tools::{MutationError, Workspace, WriteMode};
use agentor_workspace::{
    InvalidSnapshotPath, SnapshotCaptureError, SnapshotChange, SnapshotPath, SnapshotPlan,
    WorkspaceRoot, WorkspaceRootError,
};
use thiserror::Error;

use super::{FileHistory, HistoryMutation, VersionReadError, as_text};

#[derive(Debug, Error)]
pub enum RestoreError {
    #[error("Restoring a file requires project write permission.")]
    PermissionDenied,
    #[error(transparent)]
    Path(#[from] InvalidSnapshotPath),
    #[error(transparent)]
    Version(#[from] VersionReadError),
    #[error("Only UTF-8 text revisions without NUL can be restored.")]
    NonText,
    #[error(transparent)]
    Root(#[from] WorkspaceRootError),
    #[error("workspace root changed")]
    RootChanged,
    #[error(transparent)]
    Capture(#[from] SnapshotCaptureError),
    #[error("Restore conflict: current file does not match the expected revision.")]
    Conflict,
    #[error(transparent)]
    Mutation(#[from] MutationError),
    #[error(transparent)]
    OperationId(Box<dyn std::error::Error>),
    #[error("File was restored, but recording operation {operation} failed: {source}. Do not retry the write.", operation = .operation.as_str())]
    AfterPublication {
        operation: ChangeSetId,
        source: FileHistoryError,
    },
}

impl FileHistory {
    /// Restore a saved text revision if the live file still matches `current`.
    /// Both versions must be recorded at `key` in this workspace. A journal failure
    /// after the strict replacement is returned as [`RestoreError::AfterPublication`].
    pub fn restore(
        &mut self,
        workspace: &Workspace,
        policy: PermissionPolicy,
        key: &HistoryPath,
        current: &FileVersionId,
        target: &FileVersionId,
    ) -> Result<HistoryMutation, RestoreError> {
        if policy.evaluate(PermissionAction::WriteProject) != PermissionDecision::Allow {
            return Err(RestoreError::PermissionDenied);
        }
        let path = SnapshotPath::new(key.as_str())?;
        let (expected, replacement) = self.load_pair(key, current, target, usize::MAX)?;
        let replacement =
            as_text(replacement.as_deref().unwrap_or(&expected)).ok_or(RestoreError::NonText)?;
        let root = WorkspaceRoot::new(workspace.root())?;
        if root.as_path() != workspace.root() {
            return Err(RestoreError::RootChanged);
        }
        let state = match SnapshotPlan::capture(&root, [path.clone()], expected.len()) {
            Err(SnapshotCaptureError::TooLarge { .. }) => return Err(RestoreError::Conflict),
            result => result?,
        };
        if !matches!(state.entries().first().map(|entry| &entry.change), Some(SnapshotChange::Contents(bytes)) if bytes == &expected)
        {
            return Err(RestoreError::Conflict);
        }
        let snapshot = workspace.read_for_edit_limited(path.as_path(), expected.len())?;
        if snapshot.text().as_bytes() != expected {
            return Err(RestoreError::Conflict);
        }
        if snapshot.text() == replacement {
            return Ok(HistoryMutation::Unchanged);
        }
        let operation = self
            .next_change_set_id()
            .map_err(RestoreError::OperationId)?;
        workspace.write_confirmed(
            path.as_path(),
            replacement.to_owned(),
            WriteMode::Replace(&snapshot),
        )?;
        let change = FileChange::Modified {
            before: FileRevision {
                path: key.clone(),
                version: current.clone(),
            },
            after: FileRevision {
                path: key.clone(),
                version: target.clone(),
            },
        };
        if let Err(source) = self.journal.record(&operation, &self.workspace, &[change]) {
            return Err(RestoreError::AfterPublication { operation, source });
        }
        Ok(HistoryMutation::Applied(operation))
    }
}
