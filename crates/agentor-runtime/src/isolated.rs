//! One foreground coding turn in a detached Git worktree, with explicit publication.

use crate::team_host::worker_error;
use std::path::Path;

use agentor_core::{PermissionAction, PermissionDecision};
use agentor_git::CommitOid;
use agentor_protocol::FinishReason;
use agentor_workspace_change::git_summary::GitSummaryError;

use crate::{
    BootstrapOptions, CancellationToken, CommandResult, PermissionMode, Runtime, RuntimeError,
    SessionCommand, SessionOptions, WorkspaceTrust, git_startup_apply::prepare_worktree,
    git_summary::checked_repository, snapshot_preview::SnapshotBaseline,
};
use agentor_workspace_change::snapshot_preview::PreparedSnapshotTransfer;

pub use agentor_team::{
    IsolatedOptions, IsolatedRun, IsolatedRunError, IsolatedTurnError, IsolatedWorkItemRun,
    WorkItemRunError,
};

/// A work item on the board of a saved session of the project, addressed the
/// way the operator sees it: by the session's number in the project catalog.
#[derive(Debug, PartialEq, Eq)]
pub struct WorkItemSelection {
    pub owner_session: u64,
    pub item: agentor_team::team::WorkItemId,
}

/// Runs the existing isolated turn for an assigned item on the durable local
/// board, with this runtime as the worker host.
pub async fn run_work_item(
    options: IsolatedOptions<'_>,
    selection: WorkItemSelection,
    cancellation: &CancellationToken,
) -> Result<IsolatedWorkItemRun, WorkItemRunError> {
    require_write_policy(options.source.policy)?;
    let environment = options
        .environment
        .as_ref()
        .ok_or(WorkItemRunError::NoEnvironment)?;
    let owner = owner_session(
        environment,
        options.source.directory,
        selection.owner_session,
    )?;
    let host = crate::team_host::RuntimeTeamHost::default();
    let selection = agentor_team::WorkItemSelection {
        owner,
        item: selection.item,
    };
    agentor_team::run_work_item(&host, options, selection, cancellation).await
}

/// The project's saved session `number`. A session keeps its number and its
/// conversation for life, so the number names the same board however many
/// conversations the environment gains afterwards.
fn owner_session(
    environment: &agentor_storage::EnvironmentRoot,
    directory: &Path,
    number: u64,
) -> Result<agentor_storage::SessionId, WorkItemRunError> {
    let (_, sessions) =
        crate::project_data::sessions(environment, directory).map_err(WorkItemRunError::Project)?;
    sessions
        .into_iter()
        .find(|session| u64::try_from(session.number) == Ok(number))
        .map(|session| session.id)
        .ok_or(WorkItemRunError::MissingSession(number))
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
    check_cancellation(cancellation)
        .map_err(|error| IsolatedRunError::BeforeCheckout(worker_error(&error)))?;

    let commit = options
        .commit_oid
        .parse::<CommitOid>()
        .map_err(|error| IsolatedRunError::Repository(error.into()))?;
    let trust = WorkspaceTrust::Trusted;
    let repository = checked_repository(
        options.source.directory,
        trust,
        GitSummaryError::WorktreePrepareTrustRequired { trust },
    )
    .map_err(IsolatedRunError::Repository)?;
    check_cancellation(cancellation)
        .map_err(|error| IsolatedRunError::BeforeCheckout(worker_error(&error)))?;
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
    check_cancellation(cancellation)
        .map_err(|error| IsolatedTurnError::Runtime(worker_error(&error)))?;
    let baseline = SnapshotBaseline::capture(checkout, options.paths)?;
    let runtime = Runtime::default();
    let session = runtime
        .open_session(SessionOptions {
            bootstrap: BootstrapOptions {
                directory: checkout,
                ..options.source
            },
            id: options.session_id,
            history: None,
            environment: None,
        })
        .map_err(|error| IsolatedTurnError::Runtime(worker_error(&error)))?;
    let mut permissions = runtime.permissions().subscribe();
    let result = tokio::select! {
        biased;
        _ = permissions.changed() => return Err(IsolatedTurnError::PermissionRequired),
        result = session.execute_turn(SessionCommand::Send(options.prompt), cancellation) => result.map_err(|error| IsolatedTurnError::Runtime(worker_error(&error)))?,
    };
    runtime
        .close_session(&session)
        .map_err(|error| IsolatedTurnError::Runtime(worker_error(&error)))?;
    check_cancellation(cancellation)
        .map_err(|error| IsolatedTurnError::Runtime(worker_error(&error)))?;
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
    check_cancellation(cancellation)
        .map_err(|error| IsolatedTurnError::Runtime(worker_error(&error)))?;
    Ok((text, transfer))
}

fn check_cancellation(token: &CancellationToken) -> Result<(), RuntimeError> {
    if token.is_cancelled() {
        return Err(RuntimeError::Cancelled);
    }
    Ok(())
}
