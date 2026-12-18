//! Read-only capture and publication preflight for Git startup transfers.

use std::path::{Path, PathBuf};

use agentor_git::{CommitOid, ReadCommitFileError, Repository, RepositoryPath};
use agentor_tools::{SnapshotPublicationPreflightError, preflight_snapshot_publication};
use agentor_workspace::{
    SnapshotCaptureError, SnapshotChange, SnapshotDifference, SnapshotEntry, SnapshotPath,
    SnapshotPlan, SnapshotPlanError, SnapshotTransition, StrictTransferError, WorkspaceRoot,
    WorkspaceRootError,
};
use thiserror::Error;

use crate::git_summary::GitSummaryError;

const MAX_SNAPSHOT_BYTES: usize = 1024 * 1024;

#[derive(Debug, Error)]
pub enum GitStartupCheckError {
    #[error("Git startup check requires at least one explicit path")]
    NoPaths,
    #[error("expected an absolute checkout path: {path:?}")]
    RelativeCheckout { path: PathBuf },
    #[error("cannot resolve the source snapshot root: {0}")]
    SourceRoot(#[source] WorkspaceRootError),
    #[error("cannot resolve the checkout snapshot root: {0}")]
    CheckoutRoot(#[source] WorkspaceRootError),
    #[error("cannot capture the source snapshot: {0}")]
    SourceCapture(#[source] SnapshotCaptureError),
    #[error("cannot capture the checkout snapshot: {0}")]
    CheckoutCapture(#[source] SnapshotCaptureError),
    #[error("cannot use {path:?} as a committed file path: {source}")]
    CommitPath {
        path: SnapshotPath,
        #[source]
        source: agentor_git::InvalidRepositoryPath,
    },
    #[error("cannot open the startup base commit: {diagnostic}")]
    CommitOpen { diagnostic: String },
    #[error("cannot read committed file {path:?}: {diagnostic}")]
    CommitRead {
        path: SnapshotPath,
        diagnostic: String,
    },
    #[error("Git startup check does not support executable committed file {path:?}")]
    ExecutableCommitFile { path: SnapshotPath },
    #[error("invalid commit snapshot: {0}")]
    CommitPlan(#[source] SnapshotPlanError),
    #[error(transparent)]
    Transfer(#[from] StrictTransferError),
    #[error(transparent)]
    Publication(#[from] SnapshotPublicationPreflightError),
}

/// Owns the commit and source working bytes for the same explicit paths.
pub struct CapturedStartupSource {
    commit: SnapshotPlan,
    source: SnapshotPlan,
}

impl CapturedStartupSource {
    fn capture(
        repository: &Repository,
        commit: &CommitOid,
        source_root: &WorkspaceRoot,
        paths: &[SnapshotPath],
    ) -> Result<Self, GitStartupCheckError> {
        let source = SnapshotPlan::capture(source_root, paths.iter().cloned(), MAX_SNAPSHOT_BYTES)
            .map_err(GitStartupCheckError::SourceCapture)?;
        let commit = capture_commit(repository, commit, &source, MAX_SNAPSHOT_BYTES)?;
        Ok(Self { commit, source })
    }

    /// Checks an existing absolute checkout against the captured versions. Reads only
    /// the checkout; all explicit paths must match the commit or the captured source.
    pub fn prepare_checkout(
        &self,
        checkout: &Path,
    ) -> Result<PreparedStartupPlan, GitStartupCheckError> {
        require_absolute_checkout(checkout)?;
        let checkout_root =
            WorkspaceRoot::new(checkout).map_err(GitStartupCheckError::CheckoutRoot)?;
        self.prepare_checkout_at(checkout_root)
    }

    fn prepare_checkout_at(
        &self,
        checkout_root: WorkspaceRoot,
    ) -> Result<PreparedStartupPlan, GitStartupCheckError> {
        let paths = self.source.entries().iter().map(|entry| entry.path.clone());
        let checkout = SnapshotPlan::capture(&checkout_root, paths, MAX_SNAPSHOT_BYTES)
            .map_err(GitStartupCheckError::CheckoutCapture)?;

        let pending = self
            .commit
            .preflight_startup_transfer(&self.source, &checkout)?;
        preflight_snapshot_publication(&pending, MAX_SNAPSHOT_BYTES)?;
        let pending = pending
            .into_iter()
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
        Ok(PreparedStartupPlan {
            checkout_root,
            pending,
        })
    }
}

/// Owns the canonical checkout root and the exact before/after bytes for pending modifications.
pub struct PreparedStartupPlan {
    checkout_root: WorkspaceRoot,
    pending: Vec<PendingModification>,
}

struct PendingModification {
    path: SnapshotPath,
    before: Vec<u8>,
    after: Vec<u8>,
}

impl PreparedStartupPlan {
    /// Returns the checkout root, ordered differences, and byte limit used by preflight.
    /// This data does not grant write permission or establish the checkout's Git identity.
    pub fn publication(
        &self,
    ) -> (
        &WorkspaceRoot,
        impl ExactSizeIterator<Item = SnapshotDifference<'_>>,
        usize,
    ) {
        let differences = self.pending.iter().map(|edit| SnapshotDifference {
            path: &edit.path,
            transition: SnapshotTransition::Modify {
                before: &edit.before,
                after: &edit.after,
            },
        });
        (&self.checkout_root, differences, MAX_SNAPSHOT_BYTES)
    }
}

/// Returns the number of pending publishable text modifications for the explicit paths.
/// See [`prepare`] for the read-only checks and their limits.
pub fn check(
    repository: &Repository,
    commit: &CommitOid,
    checkout: &Path,
    paths: &[SnapshotPath],
) -> Result<usize, GitStartupCheckError> {
    let plan = prepare(repository, commit, checkout, paths)?;
    let (_, differences, _) = plan.publication();
    Ok(differences.len())
}

/// Captures the commit and source once before a new worktree is created. Checks that
/// every transition from the commit to the source is publishable if the checkout
/// starts at the commit. The actual checkout still needs [`CapturedStartupSource::prepare_checkout`].
/// See [`prepare`] for the caller's trust obligations and snapshot limits.
pub fn capture_startup_source(
    repository: &Repository,
    commit: &CommitOid,
    paths: &[SnapshotPath],
) -> Result<CapturedStartupSource, GitStartupCheckError> {
    if paths.is_empty() {
        return Err(GitStartupCheckError::NoPaths);
    }
    let source_root =
        WorkspaceRoot::new(repository.root()).map_err(GitStartupCheckError::SourceRoot)?;
    let captured = CapturedStartupSource::capture(repository, commit, &source_root, paths)?;
    let delta = captured
        .commit
        .preflight_strict_transfer(&captured.source, &captured.commit)?;
    preflight_snapshot_publication(&delta, MAX_SNAPSHOT_BYTES)?;
    Ok(captured)
}

/// Prepares pending publishable text modifications for the explicit paths.
/// The caller must establish trust in `repository` and verify that it represents the
/// exact source worktree root. `checkout` must be an existing absolute directory.
/// Working file bytes are read directly, regardless of what is staged. Commit bytes
/// come from local Git objects. Each of the three snapshots has its own 1 MiB limit.
///
/// Snapshot comparisons cover only presence and exact bytes. Executable entries in
/// the commit are rejected. Filesystem permissions (including execute bits) in the
/// source and checkout, and Git index modes, are outside the check. No files are
/// changed. Capture is not atomic, so the trees must remain stable for a consistent
/// result. Path aliases and writability are outside publication preflight.
/// Changes already present in the checkout are skipped before publication preflight.
pub fn prepare(
    repository: &Repository,
    commit: &CommitOid,
    checkout: &Path,
    paths: &[SnapshotPath],
) -> Result<PreparedStartupPlan, GitStartupCheckError> {
    if paths.is_empty() {
        return Err(GitStartupCheckError::NoPaths);
    }
    require_absolute_checkout(checkout)?;

    let source_root =
        WorkspaceRoot::new(repository.root()).map_err(GitStartupCheckError::SourceRoot)?;
    let checkout_root = WorkspaceRoot::new(checkout).map_err(GitStartupCheckError::CheckoutRoot)?;
    CapturedStartupSource::capture(repository, commit, &source_root, paths)?
        .prepare_checkout_at(checkout_root)
}

fn require_absolute_checkout(checkout: &Path) -> Result<(), GitStartupCheckError> {
    if !checkout.is_absolute() {
        return Err(GitStartupCheckError::RelativeCheckout {
            path: checkout.to_owned(),
        });
    }
    Ok(())
}

pub(crate) fn capture_commit(
    repository: &Repository,
    commit: &CommitOid,
    source: &SnapshotPlan,
    mut remaining: usize,
) -> Result<SnapshotPlan, GitStartupCheckError> {
    let reader =
        repository
            .open_commit(commit)
            .map_err(|error| GitStartupCheckError::CommitOpen {
                diagnostic: commit_diagnostic(error),
            })?;
    let mut entries = Vec::with_capacity(source.entries().len());
    for SnapshotEntry { path, .. } in source.entries() {
        let git_path = RepositoryPath::new(path.as_str()).map_err(|source| {
            GitStartupCheckError::CommitPath {
                path: path.clone(),
                source,
            }
        })?;
        let file = reader.read_file(&git_path, remaining).map_err(|error| {
            GitStartupCheckError::CommitRead {
                path: path.clone(),
                diagnostic: commit_diagnostic(error),
            }
        })?;
        let change = match file {
            Some(file) => {
                if file.executable {
                    return Err(GitStartupCheckError::ExecutableCommitFile { path: path.clone() });
                }
                remaining -= file.bytes.len();
                SnapshotChange::Contents(file.bytes)
            }
            None => SnapshotChange::Delete,
        };
        entries.push(SnapshotEntry {
            path: path.clone(),
            change,
        });
    }
    SnapshotPlan::new(entries).map_err(GitStartupCheckError::CommitPlan)
}

fn commit_diagnostic(error: ReadCommitFileError) -> String {
    match error {
        ReadCommitFileError::Git(error) => GitSummaryError::from(error).to_string(),
        error => error.to_string(),
    }
}

#[cfg(test)]
#[path = "git_startup_check_tests.rs"]
mod tests;
