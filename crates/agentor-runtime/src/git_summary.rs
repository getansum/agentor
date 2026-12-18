//! Trusted Git worktree discovery, status and local worktree operations.

use std::path::{Path, PathBuf};

use agentor_core::WorkspaceTrust;
use agentor_git::{CancellationToken, GitError, Repository, RepositoryStatus};
pub use agentor_git::{RenameKind, StatusEntry, Worktree, WorktreeFlag, WorktreeHead};
use agentor_workspace::SnapshotPath;
use thiserror::Error;

use crate::{git_startup_apply, git_startup_check};

/// Status entries in Git's order, with paths relative to the worktree root.
#[derive(Debug)]
pub struct GitSummary(RepositoryStatus);

impl GitSummary {
    pub fn status(&self) -> &RepositoryStatus {
        &self.0
    }
}

/// Local worktree metadata in Git's order, including entries whose paths are missing.
#[derive(Debug)]
pub struct GitWorktreeList(Vec<Worktree>);

impl GitWorktreeList {
    pub fn worktrees(&self) -> &[Worktree] {
        &self.0
    }

    pub fn into_worktrees(self) -> Vec<Worktree> {
        self.0
    }
}

#[derive(Debug, Error)]
pub enum GitSummaryError {
    #[error(
        "Git status requires a trusted workspace (current trust: {trust:?}); Git may run configured clean filters"
    )]
    TrustRequired { trust: WorkspaceTrust },
    #[error("Git worktree listing requires a trusted workspace (current trust: {trust:?})")]
    WorktreeListTrustRequired { trust: WorkspaceTrust },
    #[error("Git worktree creation requires a trusted workspace (current trust: {trust:?})")]
    WorktreeAddTrustRequired { trust: WorkspaceTrust },
    #[error("Git startup check requires a trusted workspace (current trust: {trust:?})")]
    StartupCheckTrustRequired { trust: WorkspaceTrust },
    #[error("Git startup apply requires a trusted workspace (current trust: {trust:?})")]
    StartupApplyTrustRequired { trust: WorkspaceTrust },
    #[error("Git worktree preparation requires a trusted workspace (current trust: {trust:?})")]
    WorktreePrepareTrustRequired { trust: WorkspaceTrust },
    #[error(transparent)]
    InvalidCommit(#[from] agentor_git::InvalidCommitOid),
    #[error(transparent)]
    AddWorktree(agentor_git::AddWorktreeError),
    #[error("no Git repository found from {directory:?}")]
    NoRepository { directory: PathBuf },
    #[error("run this command from the Git worktree root: {root:?}")]
    NotWorktreeRoot { root: PathBuf },
    #[error("could not resolve workspace path {path:?}: {source}")]
    ResolvePath {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("{diagnostic}")]
    Git { diagnostic: String },
}

impl From<GitError> for GitSummaryError {
    fn from(error: GitError) -> Self {
        let diagnostic = match error {
            // Git or an invoked clean filter can write arbitrary file data to stderr.
            GitError::Failed {
                operation,
                directory,
                exit_status,
                ..
            } => {
                format!("Git failed to {operation} in {directory:?} ({exit_status})")
            }
            GitError::Run {
                operation,
                directory,
                source,
            } => {
                format!(
                    "cannot run Git to {operation} in {directory:?}: {:?}",
                    source.to_string()
                )
            }
            error @ (GitError::NoWorkTree { .. } | GitError::InvalidOutput { .. }) => {
                error.to_string()
            }
        };
        Self::Git { diagnostic }
    }
}

/// Reads status on explicit user request, using the trust decision for this worktree.
/// Trust is required before discovery because status may run configured clean filters.
pub fn summarize(directory: &Path, trust: WorkspaceTrust) -> Result<GitSummary, GitSummaryError> {
    let repository =
        checked_repository(directory, trust, GitSummaryError::TrustRequired { trust })?;
    Ok(GitSummary(repository.status()?))
}

/// Reads local worktree metadata on explicit user request from a trusted worktree root.
pub fn list_worktrees(
    directory: &Path,
    trust: WorkspaceTrust,
) -> Result<GitWorktreeList, GitSummaryError> {
    let repository = checked_repository(
        directory,
        trust,
        GitSummaryError::WorktreeListTrustRequired { trust },
    )?;
    Ok(GitWorktreeList(repository.worktrees()?))
}

/// Requires trust before discovery and rejects subdirectories of the discovered worktree.
/// `trust_error` is the diagnostic for the operation the caller intends to perform.
pub fn checked_repository(
    directory: &Path,
    trust: WorkspaceTrust,
    trust_error: GitSummaryError,
) -> Result<Repository, GitSummaryError> {
    checked_repository_with_cancellation(directory, trust, trust_error, &CancellationToken::new())
}

pub(crate) fn checked_repository_with_cancellation(
    directory: &Path,
    trust: WorkspaceTrust,
    trust_error: GitSummaryError,
    cancellation: &CancellationToken,
) -> Result<Repository, GitSummaryError> {
    if trust != WorkspaceTrust::Trusted {
        return Err(trust_error);
    }
    let repository =
        Repository::discover_with_cancellation(directory, cancellation)?.ok_or_else(|| {
            GitSummaryError::NoRepository {
                directory: directory.to_owned(),
            }
        })?;
    let canonical = |path: &Path| {
        path.canonicalize()
            .map_err(|source| GitSummaryError::ResolvePath {
                path: path.to_owned(),
                source,
            })
    };
    if canonical(directory)? != canonical(repository.root())? {
        return Err(GitSummaryError::NotWorktreeRoot {
            root: repository.root().to_owned(),
        });
    }
    Ok(repository)
}

/// Creates a detached worktree from the given commit OID after verifying source trust.
/// The caller must authorize creation at the destination separately.
pub fn add_worktree(
    directory: &Path,
    trust: WorkspaceTrust,
    destination: &Path,
    commit_oid: &str,
) -> Result<PathBuf, GitSummaryError> {
    let commit = commit_oid.parse::<agentor_git::CommitOid>()?;
    let repository = checked_repository(
        directory,
        trust,
        GitSummaryError::WorktreeAddTrustRequired { trust },
    )?;
    repository
        .add_detached_worktree(&commit, destination)
        .map_err(GitSummaryError::from)
}

impl From<agentor_git::AddWorktreeError> for GitSummaryError {
    fn from(error: agentor_git::AddWorktreeError) -> Self {
        match error {
            agentor_git::AddWorktreeError::Git(error) => error.into(),
            error => GitSummaryError::AddWorktree(error),
        }
    }
}

#[derive(Debug, Error)]
pub enum GitStartupError {
    #[error(transparent)]
    Repository(#[from] GitSummaryError),
    #[error(transparent)]
    Check(#[from] git_startup_check::GitStartupCheckError),
    #[error(transparent)]
    Apply(#[from] git_startup_apply::StartupApplyError),
    #[error(transparent)]
    Prepare(#[from] git_startup_apply::WorktreePrepareError),
}

/// Capture the trusted source before creating the authorized detached worktree.
/// On partial publication, report each confirmed path in publication order.
pub fn prepare_worktree(
    directory: &Path,
    trust: WorkspaceTrust,
    commit_oid: &str,
    destination: &Path,
    paths: &[SnapshotPath],
    report_partial: impl FnMut(&SnapshotPath),
) -> Result<(PathBuf, usize), GitStartupError> {
    let commit = commit_oid.parse().map_err(GitSummaryError::InvalidCommit)?;
    let repository = checked_repository(
        directory,
        trust,
        GitSummaryError::WorktreePrepareTrustRequired { trust },
    )?;
    Ok(git_startup_apply::prepare_worktree_reporting_partial(
        &repository,
        &commit,
        destination,
        paths,
        report_partial,
    )?)
}

/// Check transferability from a trusted source without modifying the checkout.
pub fn check_startup(
    directory: &Path,
    trust: WorkspaceTrust,
    commit_oid: &str,
    checkout: &Path,
    paths: &[SnapshotPath],
) -> Result<usize, GitStartupError> {
    let commit = commit_oid.parse().map_err(GitSummaryError::InvalidCommit)?;
    let repository = checked_repository(
        directory,
        trust,
        GitSummaryError::StartupCheckTrustRequired { trust },
    )?;
    Ok(git_startup_check::check(
        &repository,
        &commit,
        checkout,
        paths,
    )?)
}

/// Transfer into an authorized checkout, reporting confirmed paths on partial failure.
pub fn apply_startup(
    directory: &Path,
    trust: WorkspaceTrust,
    commit_oid: &str,
    checkout: &Path,
    paths: &[SnapshotPath],
    report_partial: impl FnMut(&SnapshotPath),
) -> Result<usize, GitStartupError> {
    let commit = commit_oid.parse().map_err(GitSummaryError::InvalidCommit)?;
    let repository = checked_repository(
        directory,
        trust,
        GitSummaryError::StartupApplyTrustRequired { trust },
    )?;
    Ok(git_startup_apply::apply_reporting_partial(
        &repository,
        &commit,
        checkout,
        paths,
        report_partial,
    )?)
}

#[cfg(test)]
#[path = "git_summary_tests.rs"]
mod tests;
