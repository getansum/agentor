use std::error::Error;

use agentor_core::{PermissionAction, PermissionDecision, PermissionPolicy};
use agentor_storage::{
    ChangeSetId, ChangeSetOrigin, FileChange, FileHistoryError, FileRevision, FileVersionError,
    HistoryPath,
};
use agentor_tools::{
    FileSnapshot, MutationError, TextModification, UndoConflict, Workspace, WriteMode, undo_text,
};
use agentor_workspace::{
    SnapshotCaptureError, SnapshotChange, SnapshotEntry, SnapshotPath, SnapshotPlan, WorkspaceRoot,
    WorkspaceRootError,
};
use thiserror::Error;

#[cfg(test)]
use super::MAX_EDIT_BYTES;
use super::{FileHistory, HistoryMutation, VersionReadError, as_text};

/// Choose which recorded modification to reverse.
#[derive(Clone, Copy)]
pub enum Reversal {
    /// Selectively reverse an existing same-path modification.
    Undo,
    /// Selectively reverse the actual modification made by a recorded Undo.
    Redo,
}

impl Reversal {
    pub fn name(self) -> &'static str {
        match self {
            Self::Undo => "Undo",
            Self::Redo => "Redo",
        }
    }

    fn origin(self, id: ChangeSetId) -> ChangeSetOrigin {
        match self {
            Self::Undo => ChangeSetOrigin::Undo { source: id },
            Self::Redo => ChangeSetOrigin::Redo { undo: id },
        }
    }
}

#[derive(Debug, Error)]
pub enum ReversalError {
    #[error("{0} requires project write permission.")]
    PermissionDenied(&'static str),
    #[error("Invalid history path: {0}")]
    InvalidHistoryPath(#[source] FileHistoryError),
    #[error("Could not read the change set: {0}")]
    Journal(#[source] FileHistoryError),
    #[error("Redo requires the ID of a recorded Undo in the current workspace.")]
    RedoRequiresUndo,
    #[error("The change set has no entry for this path in the current workspace.")]
    NoMatchingChange,
    #[error("The change set has more than one entry touching this path.")]
    MultipleChanges,
    #[error("{0} requires an existing file modified at the same path in both revisions.")]
    UnsupportedChange(&'static str),
    #[error(transparent)]
    Version(#[from] VersionReadError),
    #[error("The saved {0} revision is not UTF-8 text without NUL.")]
    NonTextVersion(&'static str),
    #[error(transparent)]
    Root(#[from] WorkspaceRootError),
    #[error("Workspace root changed.")]
    RootChanged,
    #[error("Could not capture the current file: {0}")]
    Capture(#[from] SnapshotCaptureError),
    #[error("The file is missing from the workspace.")]
    MissingFile,
    #[error("Could not read the current file for editing: {0}")]
    EditSnapshot(#[source] MutationError),
    #[error("{0} conflict: the current file changed while it was being read.")]
    InconsistentSnapshot(&'static str),
    #[error("{0} conflict: the selected modification overlaps later changes.")]
    Conflict(&'static str, #[source] UndoConflict),
    #[error(transparent)]
    OperationId(Box<dyn Error>),
    #[error(transparent)]
    SaveVersion(#[from] FileVersionError),
    #[error(transparent)]
    Mutation(MutationError),
    #[error("{name} was applied, but recording operation {operation} failed: {source}. Do not retry the write.", operation = .operation.as_str())]
    AfterPublication {
        name: &'static str,
        operation: ChangeSetId,
        source: FileHistoryError,
    },
}

impl FileHistory {
    /// Undo or redo one exact-path modification while preserving independent later edits.
    /// Publication strictly replaces the observed file. A journal failure after the write
    /// is returned as [`ReversalError::AfterPublication`]. No-op reversals are not recorded.
    pub fn reverse(
        &mut self,
        reversal: Reversal,
        workspace: &Workspace,
        policy: PermissionPolicy,
        source: ChangeSetId,
        path: &SnapshotPath,
    ) -> Result<HistoryMutation, ReversalError> {
        let name = reversal.name();
        agentor_diagnostics::info!(event = "history_reversal_started", operation = name, path = %path.as_path().display(), source_change_set = source.as_str());
        if policy.evaluate(PermissionAction::WriteProject) != PermissionDecision::Allow {
            agentor_diagnostics::warn!(
                event = "history_reversal_failed",
                operation = name,
                stage = "permission"
            );
            return Err(ReversalError::PermissionDenied(name));
        }
        if let Some(result) = self.reverse_presence(reversal, workspace, policy, &source, path)? {
            return Ok(result);
        }
        let plan = self
            .prepare_reversal(reversal, &source, path, workspace)
            .inspect_err(|_| {
                agentor_diagnostics::warn!(
                    event = "history_reversal_failed",
                    operation = name,
                    stage = "prepare"
                )
            })?;
        if plan.text == plan.snapshot.text() {
            agentor_diagnostics::info!(
                event = "history_reversal_finished",
                operation = name,
                changed = false
            );
            return Ok(HistoryMutation::Unchanged);
        }
        let operation = self
            .next_change_set_id()
            .map_err(ReversalError::OperationId)?;
        let change = FileChange::Modified {
            before: FileRevision {
                path: plan.history_path.clone(),
                version: self.versions.put(plan.snapshot.text().as_bytes())?,
            },
            after: FileRevision {
                path: plan.history_path,
                version: self.versions.put(plan.text.as_bytes())?,
            },
        };
        workspace
            .write(
                path.as_path(),
                &plan.text,
                WriteMode::Replace(&plan.snapshot),
            )
            .map_err(ReversalError::Mutation)?;
        if let Err(source) = self.journal.record_with_origin(
            &operation,
            &self.workspace,
            &[change],
            &reversal.origin(source),
        ) {
            agentor_diagnostics::warn!(
                event = "history_reversal_failed",
                operation = name,
                stage = "after_publication",
                change_set_id = operation.as_str(),
                retry_safe = false
            );
            return Err(ReversalError::AfterPublication {
                name,
                operation,
                source,
            });
        }
        agentor_diagnostics::info!(
            event = "history_reversal_finished",
            operation = name,
            changed = true,
            change_set_id = operation.as_str()
        );
        Ok(HistoryMutation::Applied(operation))
    }

    fn reverse_presence(
        &mut self,
        reversal: Reversal,
        workspace: &Workspace,
        policy: PermissionPolicy,
        source: &ChangeSetId,
        path: &SnapshotPath,
    ) -> Result<Option<HistoryMutation>, ReversalError> {
        let key = HistoryPath::new(path.as_str()).map_err(ReversalError::InvalidHistoryPath)?;
        let entries = self
            .journal
            .change_set_for_path(&self.workspace, source, &key)
            .map_err(ReversalError::Journal)?;
        let [entry] = entries.as_slice() else {
            return Ok(None);
        };
        let (revision, deleting) = match &entry.change {
            FileChange::Created { after } => (after, true),
            FileChange::Deleted { before } => (before, false),
            _ => return Ok(None),
        };
        if matches!(reversal, Reversal::Redo)
            && !matches!(
                self.journal
                    .change_set_origin(&self.workspace, source)
                    .map_err(ReversalError::Journal)?,
                Some(ChangeSetOrigin::Undo { .. })
            )
        {
            return Err(ReversalError::RedoRequiresUndo);
        }
        if deleting && policy.evaluate(PermissionAction::DeleteProject) != PermissionDecision::Allow
        {
            return Err(ReversalError::PermissionDenied(
                "Deleting a file during Undo/Redo",
            ));
        }
        let root = WorkspaceRoot::new(workspace.root())?;
        if root.as_path() != workspace.root() {
            return Err(ReversalError::RootChanged);
        }
        let bytes = self.load_version("Saved", &revision.version, usize::MAX)?;
        let text = as_text(&bytes).ok_or(ReversalError::NonTextVersion("saved"))?;
        let operation = self
            .next_change_set_id()
            .map_err(ReversalError::OperationId)?;
        let change = if deleting {
            workspace
                .publish_snapshot_delete(path, &bytes, bytes.len())
                .map_err(ReversalError::Mutation)?;
            FileChange::Deleted {
                before: revision.clone(),
            }
        } else {
            workspace
                .publish_snapshot_create(path, text)
                .map_err(ReversalError::Mutation)?;
            FileChange::Created {
                after: revision.clone(),
            }
        };
        if let Err(source) = self.journal.record_with_origin(
            &operation,
            &self.workspace,
            &[change],
            &reversal.origin(source.clone()),
        ) {
            return Err(ReversalError::AfterPublication {
                name: reversal.name(),
                operation,
                source,
            });
        }
        Ok(Some(HistoryMutation::Applied(operation)))
    }

    /// Resolve and reverse one modification in memory. The two bounded live reads must agree;
    /// they do not form an atomic observation. Publication uses the strict edit snapshot.
    fn prepare_reversal(
        &self,
        reversal: Reversal,
        source: &ChangeSetId,
        path: &SnapshotPath,
        workspace: &Workspace,
    ) -> Result<ReversalPlan, ReversalError> {
        if matches!(reversal, Reversal::Redo) {
            let origin = self
                .journal
                .change_set_origin(&self.workspace, source)
                .map_err(ReversalError::Journal)?;
            if !matches!(origin, Some(ChangeSetOrigin::Undo { .. })) {
                return Err(ReversalError::RedoRequiresUndo);
            }
        }
        let history_path =
            HistoryPath::new(path.as_str()).map_err(ReversalError::InvalidHistoryPath)?;
        let entries = self
            .journal
            .change_set_for_path(&self.workspace, source, &history_path)
            .map_err(ReversalError::Journal)?;
        let change = match entries.as_slice() {
            [] => return Err(ReversalError::NoMatchingChange),
            [entry] => &entry.change,
            _ => return Err(ReversalError::MultipleChanges),
        };
        let (before, after) = match change {
            FileChange::Modified { before, after }
                if before.path == history_path && after.path == history_path =>
            {
                (before, after)
            }
            _ => return Err(ReversalError::UnsupportedChange(reversal.name())),
        };

        let before_bytes = self.load_version("Before", &before.version, usize::MAX)?;
        let after_bytes = (before.version != after.version)
            .then(|| self.load_version("After", &after.version, usize::MAX))
            .transpose()?;
        let before = as_text(&before_bytes).ok_or(ReversalError::NonTextVersion("before"))?;
        let after = as_text(after_bytes.as_deref().unwrap_or(&before_bytes))
            .ok_or(ReversalError::NonTextVersion("after"))?;

        let root = WorkspaceRoot::new(workspace.root())?;
        if root.as_path() != workspace.root() {
            return Err(ReversalError::RootChanged);
        }
        let captured = SnapshotPlan::capture(&root, [path.clone()], usize::MAX)?;
        let [
            SnapshotEntry {
                change: SnapshotChange::Contents(bytes),
                ..
            },
        ] = captured.entries()
        else {
            return Err(ReversalError::MissingFile);
        };
        let snapshot = workspace
            .read_for_edit_limited(path.as_path(), bytes.len())
            .map_err(ReversalError::EditSnapshot)?;
        if snapshot.text().as_bytes() != bytes.as_slice() {
            return Err(ReversalError::InconsistentSnapshot(reversal.name()));
        }
        let text = undo_text(snapshot.text(), &[TextModification { before, after }])
            .map_err(|error| ReversalError::Conflict(reversal.name(), error))?;
        Ok(ReversalPlan {
            history_path,
            snapshot,
            text,
        })
    }
}

#[derive(Debug)]
struct ReversalPlan {
    history_path: HistoryPath,
    snapshot: FileSnapshot,
    text: String,
}

#[cfg(test)]
#[path = "reversal_tests.rs"]
mod tests;
