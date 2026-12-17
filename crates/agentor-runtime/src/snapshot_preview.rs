//! Capture, preview and publication for explicit workspace snapshot paths.

use std::borrow::Cow;
use std::fmt;
use std::io;
use std::path::Path;

use agentor_tools::{
    ConfirmedEdit, SnapshotAutoMergeEdit, SnapshotAutoMergeError, SnapshotPlanPublicationError,
    SnapshotPublicationError, SnapshotPublicationPreflightError, Workspace,
    preflight_auto_merge_transfer, preflight_snapshot_publication,
};
use agentor_workspace::{
    SnapshotCaptureError, SnapshotDifference, SnapshotPath, SnapshotPlan, SnapshotTransition,
    StrictTransferError, WorkspaceRoot, WorkspaceRootError,
};
use thiserror::Error;

const MAX_SNAPSHOT_BYTES: usize = 1024 * 1024;

pub mod history;

/// How pending changes are calculated before preview or strict publication.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum SnapshotTransferMode {
    /// Reject a proposed change if current has diverged from both snapshots.
    #[default]
    Strict,
    /// Merge changes to existing UTF-8 files without NUL in all three snapshots.
    AutoMerge,
}

/// Pending changes in snapshot path order. The summary owns paths and kinds only.
#[derive(Debug)]
pub struct SnapshotPreview(Vec<(SnapshotPath, ChangeKind)>);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChangeKind {
    Create,
    Modify,
    Delete,
}

impl SnapshotPreview {
    pub fn changes(&self) -> &[(SnapshotPath, ChangeKind)] {
        &self.0
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SnapshotTree {
    Base,
    Proposed,
    Current,
}

impl fmt::Display for SnapshotTree {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Base => "base",
            Self::Proposed => "proposed",
            Self::Current => "current",
        })
    }
}

#[derive(Debug, Error)]
pub enum SnapshotPreviewError {
    #[error("snapshot transfer requires at least one explicit path")]
    NoPaths,
    #[error("cannot resolve the {tree} snapshot root: {source}")]
    Root {
        tree: SnapshotTree,
        #[source]
        source: WorkspaceRootError,
    },
    #[error("cannot capture the {tree} snapshot: {source}")]
    Capture {
        tree: SnapshotTree,
        #[source]
        source: SnapshotCaptureError,
    },
    #[error(transparent)]
    Transfer(#[from] StrictTransferError),
    #[error(transparent)]
    AutoMerge(#[from] SnapshotAutoMergeError),
}

/// Reads the same nonempty list of file paths in base, proposed, and current, in
/// that order. Root resolution follows links as in [`WorkspaceRoot::new`].
/// Each snapshot has an independent 1 MiB total content limit. Missing files
/// count as absent states.
///
/// Returns only changes still pending in current, or the first error without a
/// partial summary. This check does not write to any tree. The caller must use
/// trusted trees and prevent concurrent changes for a consistent preview;
/// the reads are not atomic, and the result is not a guarantee of later applicability.
pub fn check(
    base: &Path,
    proposed: &Path,
    current: &Path,
    paths: Vec<SnapshotPath>,
    mode: SnapshotTransferMode,
) -> Result<SnapshotPreview, SnapshotPreviewError> {
    let snapshots = TransferSnapshots::capture(base, proposed, current, &paths)?;
    let pending = snapshots.pending(mode)?;
    let changes = pending
        .differences()
        .iter()
        .map(|difference| {
            let kind = match difference.transition {
                SnapshotTransition::Create { .. } => ChangeKind::Create,
                SnapshotTransition::Modify { .. } => ChangeKind::Modify,
                SnapshotTransition::Delete { .. } => ChangeKind::Delete,
            };
            (difference.path.clone(), kind)
        })
        .collect();
    Ok(SnapshotPreview(changes))
}

#[derive(Debug, Error)]
pub enum SnapshotCheckError {
    #[error(transparent)]
    Transfer(#[from] SnapshotPreviewError),
    #[error(transparent)]
    Publication(#[from] SnapshotPublicationPreflightError),
}

/// Captures the explicit paths with the same limits as [`check`], then validates
/// the pending strict transfer against the publication rules. Returns only the
/// number of pending modifications that pass validation, without writing.
/// The reads are not atomic. Target aliases, concurrent changes, and write
/// permissions are checked separately during publication.
pub fn check_publication(
    base: &Path,
    proposed: &Path,
    current: &Path,
    paths: Vec<SnapshotPath>,
) -> Result<usize, SnapshotCheckError> {
    let snapshots = TransferSnapshots::capture(base, proposed, current, &paths)?;
    let pending = snapshots
        .base
        .preflight_strict_transfer(&snapshots.proposed, &snapshots.current)
        .map_err(SnapshotPreviewError::from)?;
    preflight_snapshot_publication(&pending, MAX_SNAPSHOT_BYTES)?;
    Ok(pending.len())
}

/// Checks explicit paths in already materialized commit, source, and checkout
/// trees with the same capture limits as [`check`]. Every checkout state must
/// match the commit or source, including paths that did not change in source.
/// Returns the number of pending modifications that pass publication preflight.
/// This check does not write. The reads are not atomic, and target aliases,
/// concurrent changes, and write permissions are checked separately during publication.
pub fn check_startup_publication(
    commit: &Path,
    source: &Path,
    checkout: &Path,
    paths: Vec<SnapshotPath>,
) -> Result<usize, SnapshotCheckError> {
    let snapshots = TransferSnapshots::capture(commit, source, checkout, &paths)?;
    let pending = snapshots
        .base
        .preflight_startup_transfer(&snapshots.proposed, &snapshots.current)
        .map_err(SnapshotPreviewError::from)?;
    preflight_snapshot_publication(&pending, MAX_SNAPSHOT_BYTES)?;
    Ok(pending.len())
}

/// A refusal before publication, or a stopped publication with a confirmed prefix.
#[derive(Debug, Error)]
pub enum SnapshotApplyError {
    #[error(transparent)]
    Preflight(#[from] SnapshotPreviewError),
    #[error("cannot open the captured current root for publication: {0}")]
    OpenCurrent(#[source] io::Error),
    #[error("the canonical current root changed after capture")]
    CurrentRootChanged,
    #[error("the destination changed since preview at {path:?}")]
    DestinationChanged { path: SnapshotPath },
    #[error("duplicate snapshot path {path:?}")]
    DuplicatePath { path: SnapshotPath },
    #[error("snapshot paths {first:?} and {second:?} refer to the same target")]
    AliasedTarget {
        first: SnapshotPath,
        second: SnapshotPath,
    },
    #[error("invalid snapshot change at {path:?}: {reason}")]
    InvalidChange {
        path: SnapshotPath,
        #[source]
        reason: SnapshotPublicationError,
    },
    #[error("snapshot publication stopped at {path:?}: {reason}")]
    Publication {
        /// Paths published before the failure, in publication order.
        confirmed: Vec<SnapshotPath>,
        path: SnapshotPath,
        #[source]
        reason: SnapshotPublicationError,
    },
}

/// The initial file states of an isolated checkout, captured before its agent runs.
/// The baseline owns the bytes and remembers the canonical checkout path.
pub struct SnapshotBaseline {
    root: WorkspaceRoot,
    initial: SnapshotPlan,
}

impl SnapshotBaseline {
    /// Captures a nonempty list of explicit paths in an initialized checkout.
    /// Use a trusted tree and capture before allowing the agent to change it.
    pub fn capture(checkout: &Path, paths: &[SnapshotPath]) -> Result<Self, SnapshotPreviewError> {
        if paths.is_empty() {
            return Err(SnapshotPreviewError::NoPaths);
        }
        let (root, initial) = capture(SnapshotTree::Base, checkout, paths.iter().cloned())?;
        Ok(Self { root, initial })
    }

    pub(crate) fn freeze(&self) -> Result<FrozenSnapshot, SnapshotPreviewError> {
        let paths = self
            .initial
            .entries()
            .iter()
            .map(|entry| entry.path.clone());
        let proposed = capture_at(SnapshotTree::Proposed, &self.root, paths)?;
        Ok(FrozenSnapshot::new(&self.initial, &proposed))
    }

    /// Reads the finished checkout and destination and plans only the agent's
    /// changes relative to the captured initial states. Neither tree is changed.
    /// Both reads use the original explicit paths and independent 1 MiB budgets.
    /// Call after the agent has stopped writing. The caller must keep both directory
    /// identities stable and pass a trusted destination. As with [`apply`], only
    /// pending modifications to existing UTF-8 files without NUL can be published.
    /// A retry must prepare anew to skip changes still present in the destination.
    pub fn prepare(
        &self,
        current: &Path,
        mode: SnapshotTransferMode,
    ) -> Result<PreparedSnapshotTransfer, SnapshotApplyError> {
        let paths = self
            .initial
            .entries()
            .iter()
            .map(|entry| entry.path.clone());
        let proposed = capture_at(SnapshotTree::Proposed, &self.root, paths.clone())?;
        prepare_transfer(&self.initial, &proposed, current, mode)
    }
}

fn prepare_transfer(
    initial: &SnapshotPlan,
    proposed: &SnapshotPlan,
    current: &Path,
    mode: SnapshotTransferMode,
) -> Result<PreparedSnapshotTransfer, SnapshotApplyError> {
    let paths = initial.entries().iter().map(|entry| entry.path.clone());
    let (current_root, current) = capture(SnapshotTree::Current, current, paths)?;
    let pending = PendingTransfer::calculate(initial, proposed, &current, mode)?;
    let pending = pending.differences();
    preflight_snapshot_publication(&pending, MAX_SNAPSHOT_BYTES)
        .map_err(SnapshotPlanPublicationError::from)
        .map_err(SnapshotApplyError::from_preflight)?;
    let edits = pending
        .iter()
        .map(|difference| {
            let SnapshotTransition::Modify { before, after } = difference.transition else {
                unreachable!("publication preflight accepts only modifications");
            };
            PendingModification {
                path: difference.path.clone(),
                before: before.to_vec(),
                after: after.to_vec(),
            }
        })
        .collect();
    Ok(PreparedSnapshotTransfer {
        current_root,
        edits,
    })
}

/// Immutable initial and proposed states of a normally finished coding turn.
#[derive(serde::Serialize, serde::Deserialize)]
pub(crate) struct FrozenSnapshot(Vec<FrozenEntry>);

#[derive(serde::Serialize, serde::Deserialize)]
struct FrozenEntry {
    path: String,
    before: Option<Vec<u8>>,
    after: Option<Vec<u8>>,
}

impl FrozenSnapshot {
    fn new(initial: &SnapshotPlan, proposed: &SnapshotPlan) -> Self {
        use agentor_workspace::SnapshotChange;
        fn bytes(change: &SnapshotChange) -> Option<Vec<u8>> {
            match change {
                SnapshotChange::Contents(bytes) => Some(bytes.clone()),
                SnapshotChange::Delete => None,
            }
        }
        Self(
            initial
                .entries()
                .iter()
                .zip(proposed.entries())
                .map(|(before, after)| FrozenEntry {
                    path: before.path.as_str().into(),
                    before: bytes(&before.change),
                    after: bytes(&after.change),
                })
                .collect(),
        )
    }

    pub(crate) fn prepare(
        &self,
        workspace: &Workspace,
    ) -> Result<PreparedSnapshotTransfer, Box<dyn std::error::Error>> {
        use agentor_workspace::{SnapshotChange, SnapshotEntry};
        if self.0.is_empty()
            || self.0.len() > 64
            || self
                .0
                .iter()
                .filter_map(|entry| entry.before.as_ref())
                .map(Vec::len)
                .sum::<usize>()
                > MAX_SNAPSHOT_BYTES
            || self
                .0
                .iter()
                .filter_map(|entry| entry.after.as_ref())
                .map(Vec::len)
                .sum::<usize>()
                > MAX_SNAPSHOT_BYTES
        {
            return Err("invalid saved coding snapshot size".into());
        }
        let plan = |after| -> Result<SnapshotPlan, Box<dyn std::error::Error>> {
            let entries = self
                .0
                .iter()
                .map(|entry| {
                    let path = SnapshotPath::new(&entry.path)?;
                    workspace.resolve(path.as_path())?;
                    let bytes = if after { &entry.after } else { &entry.before };
                    Ok(SnapshotEntry {
                        path,
                        change: bytes
                            .clone()
                            .map_or(SnapshotChange::Delete, SnapshotChange::Contents),
                    })
                })
                .collect::<Result<Vec<_>, Box<dyn std::error::Error>>>()?;
            Ok(SnapshotPlan::new(entries)?)
        };
        Ok(prepare_transfer(
            &plan(false)?,
            &plan(true)?,
            workspace.root(),
            SnapshotTransferMode::AutoMerge,
        )?)
    }
}

/// A validated transfer of exact versions into one canonical destination.
/// Preparing a transfer does not resolve target aliases or authorize writing.
pub struct PreparedSnapshotTransfer {
    current_root: WorkspaceRoot,
    edits: Vec<PendingModification>,
}

struct PendingModification {
    path: SnapshotPath,
    before: Vec<u8>,
    after: Vec<u8>,
}

impl PreparedSnapshotTransfer {
    /// The pending paths, in publication order. An empty plan is a no-op.
    pub fn paths(&self) -> impl ExactSizeIterator<Item = &SnapshotPath> {
        self.edits.iter().map(|edit| &edit.path)
    }

    pub(crate) fn oversized_revisions(&self, limit: usize) -> Option<&SnapshotPath> {
        self.edits
            .iter()
            .find(|edit| edit.before.len() > limit || edit.after.len() > limit)
            .map(|edit| &edit.path)
    }

    /// Check all previewed target versions before starting a one-shot publication.
    /// The publisher still checks each version again immediately before its write.
    pub(crate) fn check_current(&self) -> Result<(), SnapshotApplyError> {
        let current = capture_at(
            SnapshotTree::Current,
            &self.current_root,
            self.paths().cloned(),
        )?;
        for (entry, edit) in current.entries().iter().zip(&self.edits) {
            if !matches!(&entry.change, agentor_workspace::SnapshotChange::Contents(bytes) if *bytes == edit.before)
            {
                return Err(SnapshotApplyError::DestinationChanged {
                    path: edit.path.clone(),
                });
            }
        }
        Ok(())
    }

    /// Publishes the captured versions after caller authorization. Does not
    /// reread the proposed tree. Rechecks destination versions and returns a
    /// confirmed prefix on failure as in [`apply`]. Consumes the prepared transfer.
    pub fn publish(self) -> Result<Vec<SnapshotPath>, SnapshotApplyError> {
        self.publish_changes(None, || true)?.into_result()
    }

    /// Publishes the captured versions and records the confirmed prefix as one
    /// change set. The caller supplies the destination workspace and a fresh change
    /// set ID, including when publishing the remaining changes after a partial result.
    /// Publication and recording have the same failure semantics as
    /// [`history::apply_with_history`]. Consumes the prepared transfer.
    pub fn publish_with_history(
        self,
        recording: crate::tools::HistoryRecording<'_>,
    ) -> Result<history::SnapshotApplyWithHistory, history::SnapshotApplyWithHistoryError> {
        history::record_publication(self.publish_changes(None, || true), recording)
    }

    pub(crate) fn publish_with_workspace_history(
        self,
        workspace: &Workspace,
        proceed: impl FnMut() -> bool,
        recording: crate::tools::HistoryRecording<'_>,
    ) -> Result<history::SnapshotApplyWithHistory, history::SnapshotApplyWithHistoryError> {
        history::record_publication(self.publish_changes(Some(workspace), proceed), recording)
    }

    fn publish_changes(
        &self,
        workspace: Option<&Workspace>,
        proceed: impl FnMut() -> bool,
    ) -> Result<Publication, SnapshotApplyError> {
        let pending: Vec<_> = self
            .edits
            .iter()
            .map(|edit| SnapshotDifference {
                path: &edit.path,
                transition: SnapshotTransition::Modify {
                    before: &edit.before,
                    after: &edit.after,
                },
            })
            .collect();
        if let Some(workspace) = workspace {
            publish_in(&self.current_root, workspace, &pending, proceed)
        } else {
            publish(&self.current_root, &pending)
        }
    }
}

/// Captures and preflights the same explicit paths as [`check`], then publishes
/// pending modifications to existing UTF-8 files without NUL in the captured
/// canonical current root. The caller must obtain explicit authorization first.
/// Publication limits each before and after version to 1 MiB, including merged text.
/// A success lists confirmed paths in snapshot order; an empty list is a no-op.
/// Capture, preflight, and plan validation failures occur before any write.
/// Publication rechecks each target and stops at the first failure, leaving the
/// confirmed prefix in place. Calling again uses fresh snapshots.
///
/// The caller must use trusted trees and keep their directory identities stable.
/// The canonical path comparison does not pin an open directory or make the
/// capture and publication atomic against concurrent filesystem changes.
pub fn apply(
    base: &Path,
    proposed: &Path,
    current: &Path,
    paths: Vec<SnapshotPath>,
    mode: SnapshotTransferMode,
) -> Result<Vec<SnapshotPath>, SnapshotApplyError> {
    TransferSnapshots::capture(base, proposed, current, &paths)?
        .publish(mode)?
        .into_result()
}

struct Publication {
    paths: Vec<SnapshotPath>,
    edits: Vec<ConfirmedEdit>,
    stopped: Option<(SnapshotPath, SnapshotPublicationError)>,
}

impl Publication {
    fn into_result(self) -> Result<Vec<SnapshotPath>, SnapshotApplyError> {
        match self.stopped {
            Some((path, reason)) => Err(SnapshotApplyError::Publication {
                confirmed: self.paths,
                path,
                reason,
            }),
            None => Ok(self.paths),
        }
    }
}

struct TransferSnapshots {
    base: SnapshotPlan,
    proposed: SnapshotPlan,
    current: SnapshotPlan,
    current_root: WorkspaceRoot,
}

enum PendingTransfer<'a> {
    Strict(Vec<SnapshotDifference<'a>>),
    AutoMerge(Vec<SnapshotAutoMergeEdit<'a>>),
}

impl<'a> PendingTransfer<'a> {
    fn differences(&self) -> Cow<'_, [SnapshotDifference<'_>]> {
        match self {
            Self::Strict(changes) => Cow::Borrowed(changes),
            Self::AutoMerge(edits) => Cow::Owned(
                edits
                    .iter()
                    .map(SnapshotAutoMergeEdit::as_difference)
                    .collect(),
            ),
        }
    }
    fn calculate(
        base: &'a SnapshotPlan,
        proposed: &'a SnapshotPlan,
        current: &'a SnapshotPlan,
        mode: SnapshotTransferMode,
    ) -> Result<Self, SnapshotPreviewError> {
        match mode {
            SnapshotTransferMode::Strict => Ok(Self::Strict(
                base.preflight_strict_transfer(proposed, current)?,
            )),
            SnapshotTransferMode::AutoMerge => Ok(Self::AutoMerge(preflight_auto_merge_transfer(
                base, proposed, current,
            )?)),
        }
    }
}

impl TransferSnapshots {
    fn capture(
        base: &Path,
        proposed: &Path,
        current: &Path,
        paths: &[SnapshotPath],
    ) -> Result<Self, SnapshotPreviewError> {
        if paths.is_empty() {
            return Err(SnapshotPreviewError::NoPaths);
        }

        let (_, base) = capture(SnapshotTree::Base, base, paths.iter().cloned())?;
        let (_, proposed) = capture(SnapshotTree::Proposed, proposed, paths.iter().cloned())?;
        let (current_root, current) =
            capture(SnapshotTree::Current, current, paths.iter().cloned())?;
        Ok(Self {
            base,
            proposed,
            current,
            current_root,
        })
    }

    fn pending(
        &self,
        mode: SnapshotTransferMode,
    ) -> Result<PendingTransfer<'_>, SnapshotPreviewError> {
        PendingTransfer::calculate(&self.base, &self.proposed, &self.current, mode)
    }

    fn publish(&self, mode: SnapshotTransferMode) -> Result<Publication, SnapshotApplyError> {
        publish(&self.current_root, &self.pending(mode)?.differences())
    }
}

impl SnapshotApplyError {
    fn from_preflight(error: SnapshotPlanPublicationError) -> Self {
        match error {
            SnapshotPlanPublicationError::DuplicatePath { path } => Self::DuplicatePath { path },
            SnapshotPlanPublicationError::AliasedTarget { first, second } => {
                Self::AliasedTarget { first, second }
            }
            SnapshotPlanPublicationError::InvalidChange { path, reason } => {
                Self::InvalidChange { path, reason }
            }
            SnapshotPlanPublicationError::Publication { .. } => {
                unreachable!("publication has not started")
            }
        }
    }
}

fn publish(
    current_root: &WorkspaceRoot,
    pending: &[SnapshotDifference<'_>],
) -> Result<Publication, SnapshotApplyError> {
    let workspace = Workspace::new(current_root).map_err(SnapshotApplyError::OpenCurrent)?;
    publish_in(current_root, &workspace, pending, || true)
}

fn publish_in(
    current_root: &WorkspaceRoot,
    workspace: &Workspace,
    pending: &[SnapshotDifference<'_>],
    proceed: impl FnMut() -> bool,
) -> Result<Publication, SnapshotApplyError> {
    if pending.is_empty() {
        return Ok(Publication {
            paths: Vec::new(),
            edits: Vec::new(),
            stopped: None,
        });
    }
    if workspace.root().as_os_str() != current_root.as_path().as_os_str() {
        return Err(SnapshotApplyError::CurrentRootChanged);
    }

    let (edits, stopped) =
        match workspace.publish_snapshot_plan_while(pending, MAX_SNAPSHOT_BYTES, proceed) {
            Ok(edits) => (edits, None),
            Err(SnapshotPlanPublicationError::Publication {
                confirmed,
                path,
                reason,
            }) => (confirmed, Some((path, reason))),
            Err(error) => return Err(SnapshotApplyError::from_preflight(error)),
        };
    // Confirmations correspond to a prefix of the plan, in the same order.
    let paths = pending
        .iter()
        .take(edits.len())
        .map(|change| change.path.clone())
        .collect();
    Ok(Publication {
        paths,
        edits,
        stopped,
    })
}

fn capture(
    tree: SnapshotTree,
    directory: &Path,
    paths: impl IntoIterator<Item = SnapshotPath>,
) -> Result<(WorkspaceRoot, SnapshotPlan), SnapshotPreviewError> {
    let root = WorkspaceRoot::new(directory)
        .map_err(|source| SnapshotPreviewError::Root { tree, source })?;
    let snapshot = capture_at(tree, &root, paths)?;
    Ok((root, snapshot))
}

fn capture_at(
    tree: SnapshotTree,
    root: &WorkspaceRoot,
    paths: impl IntoIterator<Item = SnapshotPath>,
) -> Result<SnapshotPlan, SnapshotPreviewError> {
    SnapshotPlan::capture(root, paths, MAX_SNAPSHOT_BYTES)
        .map_err(|source| SnapshotPreviewError::Capture { tree, source })
}

#[cfg(test)]
mod tests;
