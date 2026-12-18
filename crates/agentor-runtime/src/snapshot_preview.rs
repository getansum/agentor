//! Capture, preview and publication for explicit workspace snapshot paths.

use std::borrow::Cow;
use std::fmt;
use std::io;
use std::path::Path;

use agentor_tools::{
    SnapshotAutoMergeEdit, SnapshotAutoMergeError, SnapshotPlanPublicationError,
    SnapshotPublicationError, SnapshotPublicationPreflightError, Workspace,
    preflight_auto_merge_transfer, preflight_snapshot_publication,
};
use agentor_workspace::{
    SnapshotCaptureError, SnapshotDifference, SnapshotPath, SnapshotPlan, SnapshotTransition,
    StrictTransferError, WorkspaceRoot, WorkspaceRootError,
};
use thiserror::Error;

const MAX_SNAPSHOT_BYTES: usize = 1024 * 1024;
/// Managed snapshots use the durable record budget, independent of CLI previews.
pub(crate) const MANAGED_RECORD_BYTES: usize = 9 * 1024 * 1024;

pub mod history;
mod receipts;
pub(crate) use receipts::{Recovery, recover as recover_receipts, recover_standalone};
mod review;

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
    #[error("snapshot publication stopped at {path:?}: {reason}{warning}", warning = if *.outcome_unknown { "; outcome unknown, inspect the file before proceeding" } else { "" })]
    Publication {
        /// Whether the stopped path was started but not confirmed.
        outcome_unknown: bool,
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

    pub(crate) fn saved_initial(&self) -> FrozenSnapshot {
        // Restore consumes only the before side. Do not persist two copies.
        let mut initial = FrozenSnapshot::new(&self.initial, &self.initial);
        for entry in &mut initial.0 {
            entry.after = None;
        }
        initial
    }

    pub(crate) fn managed(
        checkout: &Path,
        paths: &[SnapshotPath],
    ) -> Result<Self, Box<dyn std::error::Error>> {
        let root = WorkspaceRoot::new(checkout)?;
        let initial = SnapshotPlan::capture(&root, paths.iter().cloned(), usize::MAX)?;
        Ok(Self { root, initial })
    }

    pub(crate) fn restore(
        root: WorkspaceRoot,
        saved: FrozenSnapshot,
        empty_initial: bool,
    ) -> Result<Self, Box<dyn std::error::Error>> {
        use agentor_workspace::{SnapshotChange, SnapshotEntry};
        if saved.0.is_empty() != empty_initial {
            return Err("invalid worker baseline size".into());
        }
        let initial = SnapshotPlan::new(
            saved
                .0
                .into_iter()
                .map(|entry| {
                    Ok::<_, Box<dyn std::error::Error>>(SnapshotEntry {
                        path: SnapshotPath::new(entry.path)?,
                        change: entry
                            .before
                            .map_or(SnapshotChange::Delete, SnapshotChange::Contents),
                    })
                })
                .collect::<Result<Vec<_>, _>>()?,
        )?;
        Ok(Self { root, initial })
    }

    pub(crate) fn freeze(
        &self,
        extra: Vec<agentor_workspace::SnapshotEntry>,
    ) -> Result<FrozenSnapshot, Box<dyn std::error::Error>> {
        let initial = SnapshotPlan::new(self.initial.entries().iter().cloned().chain(extra))?;
        let paths = initial.entries().iter().map(|entry| entry.path.clone());
        let proposed = SnapshotPlan::capture(&self.root, paths, usize::MAX)?;
        let mut frozen = FrozenSnapshot::new(&initial, &proposed);
        frozen.0.retain(|entry| entry.before != entry.after);
        Ok(frozen)
    }

    pub(crate) fn contains(&self, path: &SnapshotPath) -> bool {
        self.initial
            .entries()
            .binary_search_by(|entry| entry.path.cmp(path))
            .is_ok()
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
    prepare_modifications(current_root, &pending.differences())
}

fn prepare_modifications(
    current_root: WorkspaceRoot,
    pending: &[SnapshotDifference<'_>],
) -> Result<PreparedSnapshotTransfer, SnapshotApplyError> {
    preflight_snapshot_publication(pending, MAX_SNAPSHOT_BYTES)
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
                before: Some(before.to_vec()),
                after: Some(after.to_vec()),
            }
        })
        .collect();
    Ok(PreparedSnapshotTransfer {
        current_root,
        edits,
    })
}

/// Immutable initial and proposed states of a normally finished coding turn.
#[derive(Default, serde::Serialize, serde::Deserialize)]
pub(crate) struct FrozenSnapshot(Vec<FrozenEntry>);

#[derive(serde::Serialize, serde::Deserialize)]
struct FrozenEntry {
    path: String,
    #[serde(with = "saved_text", skip_serializing_if = "Option::is_none", default)]
    before: Option<Vec<u8>>,
    #[serde(with = "saved_text", skip_serializing_if = "Option::is_none", default)]
    after: Option<Vec<u8>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    before_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    after_id: Option<String>,
}

/// Budget both the retained bytes and the serialized reference. JSON escaping
/// applies to paths, not the text stored separately in the version database.
pub(crate) fn saved_entry_size(
    entry: &agentor_workspace::SnapshotEntry,
) -> Result<usize, serde_json::Error> {
    let (size, before_id) = match &entry.change {
        agentor_workspace::SnapshotChange::Contents(bytes) => (bytes.len(), Some("0".repeat(64))),
        agentor_workspace::SnapshotChange::Delete => (0, None),
    };
    Ok(serde_json::to_vec(&FrozenEntry {
        path: entry.path.as_str().into(),
        before: None,
        after: None,
        before_id,
        after_id: None,
    })?
    .len()
        + 1
        + size)
}

// Persist UTF-8 once rather than encoding each byte as a decimal JSON number.
// Previous sessions stored arrays; retain their exact bytes on restore.
mod saved_text {
    use serde::{Deserialize, Deserializer, Serializer};

    pub(super) fn serialize<S: Serializer>(
        value: &Option<Vec<u8>>,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        match value {
            Some(bytes) => serializer
                .serialize_str(std::str::from_utf8(bytes).map_err(serde::ser::Error::custom)?),
            None => serializer.serialize_none(),
        }
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Option<Vec<u8>>, D::Error> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Saved {
            Text(String),
            Bytes(Vec<u8>),
        }
        Ok(
            Option::<Saved>::deserialize(deserializer)?.map(|saved| match saved {
                Saved::Text(text) => text.into_bytes(),
                Saved::Bytes(bytes) => bytes,
            }),
        )
    }
}

impl FrozenSnapshot {
    pub(crate) fn save_versions(
        &mut self,
        versions: &mut agentor_storage::FileVersionStore,
    ) -> Result<(), Box<dyn std::error::Error>> {
        for entry in &mut self.0 {
            let mut save =
                |bytes: Option<Vec<u8>>| -> Result<Option<String>, Box<dyn std::error::Error>> {
                    bytes
                        .map(|bytes| {
                            crate::file_history::as_text(&bytes).ok_or("invalid frozen text")?;
                            Ok(versions.put(&bytes)?.as_str().to_owned())
                        })
                        .transpose()
                };
            entry.before_id = save(entry.before.take())?;
            entry.after_id = save(entry.after.take())?;
        }
        Ok(())
    }

    pub(crate) fn load_versions(
        &mut self,
        versions: &agentor_storage::FileVersionStore,
    ) -> Result<(), Box<dyn std::error::Error>> {
        for entry in &mut self.0 {
            SnapshotPath::new(&entry.path)?;
            for (bytes, id) in [
                (&mut entry.before, &mut entry.before_id),
                (&mut entry.after, &mut entry.after_id),
            ] {
                if let Some(id) = id.take() {
                    if bytes.is_some() {
                        return Err("ambiguous frozen version".into());
                    }
                    let version = agentor_storage::FileVersionId::new(id)?;
                    let content = versions.load(&version)?.ok_or("missing frozen version")?;
                    crate::file_history::as_text(&content).ok_or("invalid frozen text")?;
                    *bytes = Some(content);
                }
            }
        }
        Ok(())
    }

    /// A second publication is not an acceptance check. Allow independent edits,
    /// flag overlapping integrations, and reject missing or reverted results.
    pub(crate) fn review_paths(
        &self,
        workspace: &Workspace,
    ) -> Result<Vec<String>, Box<dyn std::error::Error>> {
        use agentor_workspace::SnapshotChange;
        let paths = self
            .paths()
            .map(SnapshotPath::new)
            .collect::<Result<Vec<_>, _>>()?;
        for path in &paths {
            workspace.check_snapshot_path(path)?;
        }
        let current =
            SnapshotPlan::capture(&WorkspaceRoot::new(workspace.root())?, paths, usize::MAX)?;
        let mut review = Vec::new();
        for (saved, entry) in self
            .0
            .iter()
            .filter(|e| e.before != e.after)
            .zip(current.entries())
        {
            if saved.path != entry.path.as_str() {
                return Err("publication paths changed".into());
            }
            let bytes = match &entry.change {
                SnapshotChange::Delete => None,
                SnapshotChange::Contents(bytes) => Some(bytes),
            };
            if bytes == saved.after.as_ref() {
                continue;
            }
            let (Some(now), Some(after)) = (bytes, saved.after.as_ref()) else {
                return Err("published file presence changed".into());
            };
            if Some(now) == saved.before.as_ref() || now.contains(&0) {
                return Err("published result reverted or invalid".into());
            }
            let current = std::str::from_utf8(now)?;
            if let Some(before) = &saved.before
                && agentor_tools::merge_text(agentor_tools::MergeSnapshots {
                    base: std::str::from_utf8(before)?,
                    current,
                    proposed: std::str::from_utf8(after)?,
                })
                .is_ok_and(|merged| merged == current)
            {
                continue;
            }
            review.push(saved.path.clone());
        }
        Ok(review)
    }

    pub(crate) fn paths(&self) -> impl Iterator<Item = &str> {
        self.0
            .iter()
            .filter(|e| e.before != e.after || e.before_id != e.after_id)
            .map(|entry| entry.path.as_str())
    }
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
                    before_id: None,
                    after_id: None,
                })
                .collect(),
        )
    }

    pub(crate) fn prepare(
        &self,
        workspace: &Workspace,
        mut resolutions: Vec<agentor_tools::builtin::delegation::Resolution>,
    ) -> Result<PreparedSnapshotTransfer, Box<dyn std::error::Error>> {
        use agentor_workspace::{SnapshotChange, SnapshotEntry};
        if self.0.is_empty() {
            return Err("invalid saved coding snapshot size".into());
        }
        let plan = |after| -> Result<SnapshotPlan, Box<dyn std::error::Error>> {
            let entries = self
                .0
                .iter()
                .map(|entry| {
                    let path = SnapshotPath::new(&entry.path)?;
                    workspace.check_snapshot_source(&path)?;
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
        let base = plan(false)?;
        let proposed = plan(true)?;
        let current_root = WorkspaceRoot::new(workspace.root())?;
        let current = SnapshotPlan::capture(
            &current_root,
            base.entries().iter().map(|entry| entry.path.clone()),
            usize::MAX,
        )?;
        let mut edits = Vec::new();
        let mut ordinary = Vec::new();
        for ((base, proposed), current) in base
            .entries()
            .iter()
            .zip(proposed.entries())
            .zip(current.entries())
        {
            if base.change == proposed.change || proposed.change == current.change {
                continue;
            }
            let bytes = |change: &SnapshotChange| match change {
                SnapshotChange::Delete => None,
                SnapshotChange::Contents(bytes) => Some(bytes.clone()),
            };
            if matches!(
                (&base.change, &proposed.change),
                (SnapshotChange::Contents(_), SnapshotChange::Contents(_))
            ) {
                if let Some(index) = resolutions
                    .iter()
                    .position(|r| r.path == base.path.as_str())
                {
                    edits.push(review::resolve(
                        base,
                        proposed,
                        current,
                        resolutions.swap_remove(index),
                    )?);
                } else {
                    ordinary.push((base.clone(), proposed.clone(), current.clone()));
                }
            } else {
                if base.change != current.change {
                    return Err(format!("publication conflict at {:?}", base.path.as_path()).into());
                }
                let before = bytes(&base.change);
                let after = bytes(&proposed.change);
                for version in before.iter().chain(after.iter()) {
                    if std::str::from_utf8(version)?.contains('\0') {
                        return Err("snapshot version contains NUL".into());
                    }
                }
                edits.push(PendingModification {
                    path: base.path.clone(),
                    before,
                    after,
                });
            }
        }
        if !resolutions.is_empty() {
            return Err("unexpected or duplicate conflict resolution".into());
        }
        let base = SnapshotPlan::new(ordinary.iter().map(|entry| entry.0.clone()))?;
        let proposed = SnapshotPlan::new(ordinary.iter().map(|entry| entry.1.clone()))?;
        let current = SnapshotPlan::new(ordinary.into_iter().map(|entry| entry.2))?;
        let merged=preflight_auto_merge_transfer(&base, &proposed, &current).map_err(|error|match error {
            SnapshotAutoMergeError::Conflict{..}=>format!("{error}; use agent_diff to inspect base/current/proposed, then supply resolutions or team_rework"),
            _=>error.to_string()
        })?;
        for edit in merged {
            let difference = edit.as_difference();
            let SnapshotTransition::Modify { before, after } = difference.transition else {
                unreachable!("auto merge prepares only modifications");
            };
            edits.push(PendingModification {
                path: difference.path.clone(),
                before: Some(before.to_vec()),
                after: Some(after.to_vec()),
            });
        }
        edits.sort_by(|a, b| a.path.cmp(&b.path));
        Ok(PreparedSnapshotTransfer {
            current_root,
            edits,
        })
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
    before: Option<Vec<u8>>,
    after: Option<Vec<u8>>,
}

impl PreparedSnapshotTransfer {
    /// The pending paths, in publication order. An empty plan is a no-op.
    pub fn paths(&self) -> impl ExactSizeIterator<Item = &SnapshotPath> {
        self.edits.iter().map(|edit| &edit.path)
    }

    /// Check all previewed target versions before starting a one-shot publication.
    /// The publisher still checks each version again immediately before its write.
    pub(crate) fn check_current(&self) -> Result<(), SnapshotApplyError> {
        for edit in &self.edits {
            let current = SnapshotPlan::capture(
                &self.current_root,
                [edit.path.clone()],
                edit.before.as_ref().map_or(0, Vec::len),
            )
            .map_err(|error| match error {
                SnapshotCaptureError::TooLarge { .. } => SnapshotApplyError::DestinationChanged {
                    path: edit.path.clone(),
                },
                source => SnapshotPreviewError::Capture {
                    tree: SnapshotTree::Current,
                    source,
                }
                .into(),
            })?;
            let bytes = match &current.entries()[0].change {
                agentor_workspace::SnapshotChange::Contents(bytes) => Some(bytes),
                agentor_workspace::SnapshotChange::Delete => None,
            };
            if bytes != edit.before.as_ref() {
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
        publish(&self.current_root, &self.differences())?.into_result()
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
        history::publish_prepared(self, recording)
    }

    pub(crate) fn publish_with_workspace_history(
        self,
        workspace: &Workspace,
        mut proceed: impl FnMut() -> bool,
        mut recording: crate::tools::HistoryRecording<'_>,
        directory: &Path,
    ) -> Result<history::SnapshotApplyWithHistory, history::SnapshotApplyWithHistoryError> {
        use history::SnapshotApplyWithHistoryError as Error;
        let pending = self.differences();
        let preflight = |source| Error::Apply {
            source,
            recorded_change_set: None,
        };
        check_managed_targets(&self.current_root, workspace, &pending).map_err(preflight)?;
        let receipts =
            receipts::Receipts::prepare(&self.current_root, directory, &pending, &mut recording)
                .map_err(Error::Setup)?;
        let mut confirmed = Vec::new();
        let mut outcome_unknown = false;
        let mut stop = None;
        for (index, &edit) in pending.iter().enumerate() {
            let result = (|| -> Result<(), SnapshotPublicationError> {
                if !proceed() {
                    return Err(SnapshotPublicationError::Cancelled);
                }
                receipts
                    .start(index)
                    .map_err(agentor_tools::MutationError::from)?;
                outcome_unknown = true;
                if let Err(reason) = publish_managed_edit(workspace, edit) {
                    if matches!(
                        reason,
                        SnapshotPublicationError::Mutation(agentor_tools::MutationError::StaleRead)
                    ) {
                        receipts
                            .rejected(index)
                            .map_err(agentor_tools::MutationError::from)?;
                        outcome_unknown = false;
                    }
                    return Err(reason);
                }
                receipts
                    .confirm(index)
                    .map_err(agentor_tools::MutationError::from)?;
                confirmed.push(edit.path.clone());
                outcome_unknown = false;
                Ok(())
            })();
            if let Err(reason) = result {
                stop = Some((edit.path.clone(), reason));
                break;
            }
        }
        let change_set = recording.change_set.clone();
        let recorded = if outcome_unknown && !receipts.still_started(confirmed.len()) {
            Err(history::SnapshotHistoryError::Recovery("publication marker durability unknown; reconcile receipts before recording history".into()))
        } else {
            receipts
                .record(recording, confirmed.len())
                .map_err(history::SnapshotHistoryError::Journal)
        };
        let publication = if let Some((path, reason)) = stop {
            Err(SnapshotApplyError::Publication {
                confirmed,
                outcome_unknown,
                path,
                reason,
            })
        } else {
            Ok(confirmed)
        };
        match (recorded, publication) {
            (Err(source), publication) => Err(Error::History {
                change_set,
                publication,
                source: Box::new(source),
            }),
            (Ok(recorded_change_set), Err(source)) => Err(Error::Apply {
                source,
                recorded_change_set,
            }),
            (Ok(recorded_change_set), Ok(confirmed)) => Ok(history::SnapshotApplyWithHistory {
                confirmed,
                recorded_change_set,
            }),
        }
    }

    pub(crate) fn deletions(&self) -> impl Iterator<Item = &SnapshotPath> {
        self.edits
            .iter()
            .filter(|edit| edit.after.is_none())
            .map(|edit| &edit.path)
    }

    fn differences(&self) -> Vec<SnapshotDifference<'_>> {
        self.edits
            .iter()
            .map(|edit| SnapshotDifference {
                path: &edit.path,
                transition: match (edit.before.as_deref(), edit.after.as_deref()) {
                    (Some(before), Some(after)) => SnapshotTransition::Modify { before, after },
                    (None, Some(after)) => SnapshotTransition::Create { after },
                    (Some(before), None) => SnapshotTransition::Delete { before },
                    (None, None) => unreachable!("empty transition"),
                },
            })
            .collect()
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
    stopped: Option<(SnapshotPath, SnapshotPublicationError)>,
}

impl Publication {
    fn into_result(self) -> Result<Vec<SnapshotPath>, SnapshotApplyError> {
        match self.stopped {
            Some((path, reason)) => Err(SnapshotApplyError::Publication {
                confirmed: self.paths,
                outcome_unknown: false,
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
    Ok(Publication { paths, stopped })
}

/// Managed startup is restricted to a newly created, verified worktree. Unlike
/// the general CLI apply command it can reproduce additions and removals.
pub(crate) fn seed_checkout(
    root: &WorkspaceRoot,
    pending: &[SnapshotDifference<'_>],
) -> Result<(), Box<dyn std::error::Error>> {
    let workspace = Workspace::new(root)?;
    check_managed_targets(root, &workspace, pending)?;
    for &edit in pending {
        publish_managed_edit(&workspace, edit)?;
    }
    Ok(())
}

fn check_managed_targets(
    root: &WorkspaceRoot,
    workspace: &Workspace,
    pending: &[SnapshotDifference<'_>],
) -> Result<(), SnapshotApplyError> {
    if workspace.root() != root.as_path() {
        return Err(SnapshotApplyError::CurrentRootChanged);
    }
    workspace
        .check_snapshot_target_aliases(pending)
        .map_err(SnapshotApplyError::from_preflight)
}

fn publish_managed_edit(
    workspace: &Workspace,
    change: SnapshotDifference<'_>,
) -> Result<(), SnapshotPublicationError> {
    let path = change.path;
    match change.transition {
        SnapshotTransition::Modify { before, after } => workspace
            .publish_snapshot_modify(
                change,
                MAX_SNAPSHOT_BYTES.max(before.len()).max(after.len()),
            )
            .map(drop),
        SnapshotTransition::Create { after } => std::str::from_utf8(after)
            .map_err(|error| {
                SnapshotPublicationError::InvalidText(io::Error::new(
                    io::ErrorKind::InvalidData,
                    error,
                ))
            })
            .and_then(|text| {
                if let Some((parent, _)) = path.as_str().rsplit_once('/') {
                    let directory = SnapshotPath::new(parent).map_err(|e| {
                        agentor_tools::MutationError::from(io::Error::new(
                            io::ErrorKind::InvalidInput,
                            e,
                        ))
                    })?;
                    workspace.ensure_snapshot_directory(&directory)?;
                }
                workspace
                    .publish_snapshot_create(path, text)
                    .map_err(Into::into)
            }),
        SnapshotTransition::Delete { before } => workspace
            .publish_snapshot_delete(path, before, before.len())
            .map_err(Into::into),
    }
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
