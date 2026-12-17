//! Authorized startup transfer into a verified detached Git worktree.

use std::path::{Path, PathBuf};

use agentor_git::{CheckWorktreeError, CommitOid, Repository};
use agentor_tools::{SnapshotPlanPublicationError, Workspace};
use agentor_workspace::SnapshotPath;
use thiserror::Error;

use crate::{git_startup_check, git_summary::GitSummaryError};

#[derive(Debug, Error)]
pub enum StartupApplyError {
    #[error(transparent)]
    Target(CheckWorktreeError),
    #[error(transparent)]
    Git(GitSummaryError),
    #[error(transparent)]
    Prepare(#[from] git_startup_check::GitStartupCheckError),
    #[error("cannot open the checked worktree: {0}")]
    Open(#[source] std::io::Error),
    #[error("the canonical checkout root changed before publication")]
    RootChanged,
    #[error(transparent)]
    Publication(SnapshotPlanPublicationError),
}

#[derive(Debug, Error)]
pub enum WorktreePrepareError {
    #[error(transparent)]
    Capture(#[from] git_startup_check::GitStartupCheckError),
    #[error(transparent)]
    Create(GitSummaryError),
    #[error("created detached Git worktree at {path:?}, but startup transfer failed: {source}")]
    Transfer {
        path: PathBuf,
        #[source]
        source: Box<StartupApplyError>,
    },
}

/// Captures and checks the source before creating the worktree. After creation,
/// failures retain the destination and report its path for inspection.
/// The caller must establish trust in the repository and authorize creation and transfer.
pub fn prepare_worktree(
    repository: &Repository,
    commit: &CommitOid,
    destination: &Path,
    paths: &[SnapshotPath],
) -> Result<(PathBuf, usize), WorktreePrepareError> {
    prepare_worktree_reporting_partial(repository, commit, destination, paths, |_| {})
}

/// Like [`prepare_worktree`], but reports the confirmed paths in order if publication stops.
/// The callback runs after publication stops, before the error is returned.
pub fn prepare_worktree_reporting_partial(
    repository: &Repository,
    commit: &CommitOid,
    destination: &Path,
    paths: &[SnapshotPath],
    on_partial: impl FnMut(&SnapshotPath),
) -> Result<(PathBuf, usize), WorktreePrepareError> {
    let source = git_startup_check::capture_startup_source(repository, commit, paths)?;
    let path = repository
        .add_detached_worktree(commit, destination)
        .map_err(GitSummaryError::from)
        .map_err(WorktreePrepareError::Create)?;
    let transfer = || {
        let target = checked_target(repository, commit, &path)?;
        let plan = source.prepare_checkout(&target)?;
        publish(repository, commit, &path, &target, &plan, on_partial)
    };
    match transfer() {
        Ok(count) => Ok((path, count)),
        Err(source) => Err(WorktreePrepareError::Transfer {
            path,
            source: Box::new(source),
        }),
    }
}

/// Publishes an explicit, confirmed startup transfer. The caller establishes source
/// trust. The checkout identity is checked before capture and again before writing.
/// These checks do not lock Git metadata or make the batch atomic.
pub fn apply(
    repository: &Repository,
    commit: &CommitOid,
    checkout: &Path,
    paths: &[SnapshotPath],
) -> Result<usize, StartupApplyError> {
    apply_reporting_partial(repository, commit, checkout, paths, |_| {})
}

/// Like [`apply`], but reports the confirmed paths in order if publication stops.
/// The callback runs after publication stops, before the error is returned.
pub fn apply_reporting_partial(
    repository: &Repository,
    commit: &CommitOid,
    checkout: &Path,
    paths: &[SnapshotPath],
    on_partial: impl FnMut(&SnapshotPath),
) -> Result<usize, StartupApplyError> {
    let target = checked_target(repository, commit, checkout)?;
    let plan = git_startup_check::prepare(repository, commit, &target, paths)?;
    publish(repository, commit, checkout, &target, &plan, on_partial)
}

fn publish(
    repository: &Repository,
    commit: &CommitOid,
    checkout: &Path,
    target: &Path,
    plan: &git_startup_check::PreparedStartupPlan,
    mut on_partial: impl FnMut(&SnapshotPath),
) -> Result<usize, StartupApplyError> {
    let (root, differences, max_bytes) = plan.publication();
    let workspace = Workspace::new(root).map_err(StartupApplyError::Open)?;
    if root.as_path().as_os_str() != target.as_os_str()
        || workspace.root().as_os_str() != target.as_os_str()
        || checked_target(repository, commit, checkout)?.as_os_str() != target.as_os_str()
    {
        return Err(StartupApplyError::RootChanged);
    }
    let pending: Vec<_> = differences.collect();
    workspace
        .publish_snapshot_plan(&pending, max_bytes)
        .map(|edits| edits.len())
        .map_err(|error| {
            if let SnapshotPlanPublicationError::Publication { confirmed, .. } = &error {
                for change in pending.iter().take(confirmed.len()) {
                    on_partial(change.path);
                }
            }
            StartupApplyError::Publication(error)
        })
}

fn checked_target(
    repository: &Repository,
    commit: &CommitOid,
    checkout: &Path,
) -> Result<PathBuf, StartupApplyError> {
    repository
        .check_detached_worktree(commit, checkout)
        .map_err(|error| match error {
            CheckWorktreeError::Git(error) => StartupApplyError::Git(error.into()),
            error => StartupApplyError::Target(error),
        })
}
