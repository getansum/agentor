//! One foreground coding turn in a detached Git worktree, with explicit publication.

use std::path::{Path, PathBuf};

use agentor_core::{PermissionAction, PermissionDecision};
use agentor_git::CommitOid;
use agentor_protocol::{FinishReason, Question};
use thiserror::Error;

use crate::{
    BootstrapOptions, CancellationToken, CommandResult, PermissionMode, Runtime, RuntimeError,
    SessionCommand, SessionId, SessionOptions, SnapshotPath, WorkspaceTrust,
    git_startup_apply::{WorktreePrepareError, prepare_worktree},
    git_summary::{GitSummaryError, checked_repository},
    snapshot_preview::{
        PreparedSnapshotTransfer, SnapshotApplyError, SnapshotBaseline, SnapshotPreviewError,
        SnapshotTransferMode,
    },
};

mod work_item;
pub use work_item::{IsolatedWorkItemRun, WorkItemRunError, WorkItemSelection, run_work_item};
pub(crate) use work_item::{publication_lock, recover_publication};

pub struct IsolatedOptions<'a> {
    /// The source repository root. The caller supplies its current trust decision
    /// in `policy`, which must explicitly grant trust and select Read/Write.
    /// Relative `config_path` is resolved in the initialized checkout, as are
    /// project configuration and instructions.
    pub source: BootstrapOptions<'a>,
    /// Full source commit object ID as text; no Git crate dependency is needed.
    pub commit_oid: &'a str,
    /// Absolute, nonexistent directory outside the source worktree.
    pub checkout: &'a Path,
    /// The nonempty list of paths to initialize, capture and consider for transfer.
    /// The list does not restrict which files the session can edit in the checkout.
    pub paths: &'a [SnapshotPath],
    pub session_id: SessionId,
    pub prompt: String,
    pub mode: SnapshotTransferMode,
}

pub struct IsolatedRun {
    pub checkout: PathBuf,
    pub text: Option<String>,
    /// Inspect the pending paths and obtain explicit authorization before publishing.
    pub transfer: PreparedSnapshotTransfer,
}

#[derive(Debug, Error)]
pub enum IsolatedRunError {
    #[error("an isolated coding turn requires an explicitly trusted source workspace")]
    TrustRequired,
    #[error("an isolated coding turn requires Read/Write mode, got {0:?}")]
    Mode(PermissionMode),
    #[error("an isolated coding turn requires a nonempty prompt")]
    EmptyPrompt,
    #[error(transparent)]
    Repository(#[from] GitSummaryError),
    #[error(transparent)]
    Prepare(#[from] WorktreePrepareError),
    #[error("isolated turn stopped before creating a worktree: {0}")]
    BeforeCheckout(#[source] RuntimeError),
    #[error(
        "isolated turn did not prepare a transfer; worktree retained at {checkout:?}: {source}"
    )]
    AfterCheckout {
        checkout: PathBuf,
        #[source]
        source: Box<IsolatedTurnError>,
    },
}

#[derive(Debug, Error)]
pub enum IsolatedTurnError {
    #[error(transparent)]
    Baseline(#[from] SnapshotPreviewError),
    #[error(transparent)]
    Runtime(#[from] RuntimeError),
    #[error("the isolated turn is waiting for an answer")]
    WaitingForAnswer(Question),
    #[error("the isolated turn requested permission that requires an interactive session")]
    PermissionRequired,
    #[error("the isolated turn ended with {0:?} instead of Stop")]
    Incomplete(FinishReason),
    #[error(transparent)]
    Transfer(#[from] SnapshotApplyError),
}

/// Starts one configured, in-memory session at a new worktree root. The caller
/// authorizes worktree creation and startup copy by calling this function with
/// the source's trusted Read/Write policy. Git isolation is not a sandbox.
///
/// The supplied policy is passed through unchanged. The private foreground
/// session has no approver: a permission request or question stops the run
/// without a plan. The session is in memory and cannot be resumed through this API.
/// Cancelling or dropping the future cannot start publication or detach a turn.
/// Any worktree created by this operation is retained.
///
/// Only a normal `Stop` result produces a plan. The caller owns that plan and
/// decides whether to publish it. Keep the trusted tree identities stable during
/// capture and publication. Git and snapshot I/O are synchronous.
pub async fn run_isolated(
    options: IsolatedOptions<'_>,
    cancellation: &CancellationToken,
) -> Result<IsolatedRun, IsolatedRunError> {
    require_write_policy(options.source.policy)?;
    if options.prompt.trim().is_empty() {
        return Err(IsolatedRunError::EmptyPrompt);
    }
    check_cancellation(cancellation).map_err(IsolatedRunError::BeforeCheckout)?;

    let commit = options
        .commit_oid
        .parse::<CommitOid>()
        .map_err(GitSummaryError::from)?;
    let trust = WorkspaceTrust::Trusted;
    let repository = checked_repository(
        options.source.directory,
        trust,
        GitSummaryError::WorktreePrepareTrustRequired { trust },
    )?;
    check_cancellation(cancellation).map_err(IsolatedRunError::BeforeCheckout)?;
    let (checkout, _) = prepare_worktree(&repository, &commit, options.checkout, options.paths)?;
    match run_checkout(options, &checkout, repository.root(), cancellation).await {
        Ok((text, transfer)) => Ok(IsolatedRun {
            checkout,
            text,
            transfer,
        }),
        Err(source) => Err(IsolatedRunError::AfterCheckout {
            checkout,
            source: Box::new(source),
        }),
    }
}

fn require_write_policy(policy: crate::PermissionPolicy) -> Result<(), IsolatedRunError> {
    if policy.evaluate(PermissionAction::ActivateExecutableSettings) != PermissionDecision::Allow {
        return Err(IsolatedRunError::TrustRequired);
    }
    if policy.mode() != PermissionMode::ReadWrite {
        return Err(IsolatedRunError::Mode(policy.mode()));
    }
    Ok(())
}

async fn run_checkout(
    options: IsolatedOptions<'_>,
    checkout: &Path,
    source: &Path,
    cancellation: &CancellationToken,
) -> Result<(Option<String>, PreparedSnapshotTransfer), IsolatedTurnError> {
    check_cancellation(cancellation)?;
    let baseline = SnapshotBaseline::capture(checkout, options.paths)?;
    let runtime = Runtime::default();
    let session = runtime.open_session(SessionOptions {
        bootstrap: BootstrapOptions {
            directory: checkout,
            ..options.source
        },
        id: options.session_id,
        journal_path: None,
        history: None,
    })?;
    let mut permissions = runtime.permissions().subscribe();
    let result = tokio::select! {
        biased;
        _ = permissions.changed() => return Err(IsolatedTurnError::PermissionRequired),
        result = session.execute_turn(SessionCommand::Send(options.prompt), cancellation, |_| Ok(())) => result?,
    };
    runtime.close_session(&session)?;
    check_cancellation(cancellation)?;
    let text = match result {
        CommandResult::Completed {
            text,
            finish_reason: FinishReason::Stop,
        } => text,
        CommandResult::Completed { finish_reason, .. } => {
            return Err(IsolatedTurnError::Incomplete(finish_reason));
        }
        CommandResult::WaitingForAnswer(question) => {
            return Err(IsolatedTurnError::WaitingForAnswer(question));
        }
    };
    let transfer = baseline.prepare(source, options.mode)?;
    check_cancellation(cancellation)?;
    Ok((text, transfer))
}

fn check_cancellation(token: &CancellationToken) -> Result<(), RuntimeError> {
    if token.is_cancelled() {
        return Err(RuntimeError::Cancelled);
    }
    Ok(())
}
