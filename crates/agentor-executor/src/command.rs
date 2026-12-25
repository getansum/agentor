//! Explicit, policy-checked local execution. The caller supplies the working
//! directory and any confirmation for the exact invocation.

use std::{
    ffi::{OsStr, OsString},
    path::{Path, PathBuf},
};

use agentor_core::{
    CommandRule, ConfirmationReason, DenialReason, PermissionAction, PermissionDecision,
    PermissionPolicy,
};
use agentor_process::{ExecRequest, OutputMirror};
mod spool;
pub mod watchdog;
pub use spool::{DiagnosticPage, LiveCapture, LiveOutputs};
use thiserror::Error;

use agentor_protocol::{CommandExecution, ExternalActionStatus};
use agentor_session_store::{
    AttemptNumber, ExternalActionAttempt, ExternalActionError, ExternalActions,
};

use crate::permissions::{AuthorizedLocalCommand, PermissionError, PreparedLocalCommand};
pub use agentor_process::{CancellationToken, ExecOutcome, ExecTermination, LocalExecError};
pub use agentor_protocol::ExternalActionKind;

/// Recorded status of a finished local command. `success` follows the process
/// exit status; cancellation and timeouts keep their own status.
pub fn action_status_from_termination(
    termination: ExecTermination,
    exit_code: Option<i64>,
    success: bool,
) -> ExternalActionStatus {
    match termination {
        ExecTermination::Exited => ExternalActionStatus::Exited { exit_code, success },
        ExecTermination::Cancelled => ExternalActionStatus::Cancelled,
        ExecTermination::TimedOut => ExternalActionStatus::TimedOut,
    }
}

/// See [`action_status_from_termination`].
pub fn action_status_from_exec(outcome: &ExecOutcome) -> ExternalActionStatus {
    action_status_from_termination(
        outcome.termination,
        outcome
            .status
            .and_then(|status| status.code())
            .map(i64::from),
        outcome.status.is_some_and(|status| status.success()),
    )
}

const OUTPUT_LIMIT: usize = 64 * 1024;
static PIPE_COMMAND_SLOTS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(5);

/// Model-visible state shared by status queries and turn notifications. Never
/// include commands or output in the automatic projection.
pub fn process_summary(
    id: usize,
    snapshot: &agentor_tasks::TaskSnapshot<serde_json::Value, serde_json::Value>,
) -> serde_json::Value {
    use agentor_tasks::{TaskOutcome, TaskStatus};
    use serde_json::json;

    let elapsed = snapshot
        .finished_at
        .unwrap_or_else(std::time::SystemTime::now)
        .duration_since(snapshot.started_at.unwrap_or(snapshot.queued_at))
        .unwrap_or_default();
    let status = match snapshot.status {
        TaskStatus::Queued => "queued",
        TaskStatus::Running => "running",
        TaskStatus::Cancelling => "cancelling",
        TaskStatus::Completed => "completed",
        TaskStatus::Failed => "failed",
        TaskStatus::Cancelled => "cancelled",
        TaskStatus::Interrupted => "interrupted",
    };
    let mut summary = json!({"id":id,"status":status,"elapsed_ms":elapsed.as_millis()});
    if let Some(TaskOutcome::Completed(data) | TaskOutcome::Failed(data)) =
        snapshot.outcome.as_deref()
    {
        for key in [
            "status",
            "success",
            "exit_code",
            "elapsed_ms",
            "timeout_reason",
        ] {
            if let Some(value) = data.get(key) {
                summary[key] = value.clone();
            }
        }
        if let Some(attempt) = data["attempt_id"]
            .as_u64()
            .or_else(|| data["diagnostics"]["attempt_id"].as_u64())
        {
            summary["attempt_id"] = json!(attempt);
        }
    }
    summary
}

mod diagnostics;
pub use diagnostics::{
    AGENT_REPLY, PROCESS_LOG, output_args, output_tool, read_diagnostic, retain_worker_reply,
};

/// The caller's confirmation for this command and its working directory.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Confirmation {
    NotProvided,
    Approved,
}

#[derive(Debug, Error)]
pub enum ProcessError {
    #[error("local execution is not permitted: {0:?}")]
    Denied(DenialReason),
    #[error("local execution requires explicit confirmation: {0:?}")]
    ConfirmationRequired(ConfirmationReason),
    #[error(transparent)]
    Execute(#[from] LocalExecError),
    #[error(transparent)]
    ExternalAction(#[from] ExternalActionError),
    #[error("diagnostic capture was interrupted after the command finished")]
    DiagnosticTask(#[source] tokio::task::JoinError),
    #[error(
        "attempt #{attempt}: observed {observed:?}, but could not save the outcome; do not rerun the command"
    )]
    UnrecordedOutcome {
        attempt: AttemptNumber,
        observed: ExternalActionStatus,
        #[source]
        source: ExternalActionError,
    },
}

#[derive(Debug, Error)]
#[error("unsupported shell executable name")]
pub struct UnsupportedShell;

/// An executable and its ordered arguments, including the platform-specific
/// options when constructed from an explicit shell and script.
pub struct LocalCommand {
    pub output: watchdog::Output,
    program: PathBuf,
    args: Vec<OsString>,
    kind: ExternalActionKind,
}

impl LocalCommand {
    pub fn monitor(&mut self, test: bool) -> watchdog::Output {
        self.output = watchdog::Output::new(test);
        self.output.clone()
    }

    pub fn direct(program: PathBuf, args: Vec<OsString>) -> Self {
        Self {
            output: watchdog::Output::new(false),
            program,
            args,
            kind: ExternalActionKind::Exec,
        }
    }

    /// Selects flags by the supplied basename without resolving aliases or symlinks.
    pub fn shell(program: PathBuf, script: OsString) -> Result<Self, UnsupportedShell> {
        Self::shell_command(program, script, false)
    }

    pub fn shell_command(
        program: PathBuf,
        script: OsString,
        interactive: bool,
    ) -> Result<Self, UnsupportedShell> {
        let flags = program
            .file_name()
            .and_then(|name| shell_flags(name, interactive))
            .ok_or(UnsupportedShell)?;
        let mut args: Vec<_> = flags.iter().map(OsString::from).collect();
        args.push(script);
        Ok(Self {
            output: watchdog::Output::new(false),
            program,
            args,
            kind: ExternalActionKind::Shell,
        })
    }

    pub fn program(&self) -> &Path {
        &self.program
    }

    pub fn args(&self) -> &[OsString] {
        &self.args
    }

    pub fn action_kind(&self) -> ExternalActionKind {
        self.kind
    }

    /// Returns the permission decision for explicit invocation with no remembered allow rule.
    pub fn permission(policy: PermissionPolicy) -> PermissionDecision {
        policy.evaluate(PermissionAction::RunLocalCommand(CommandRule::NoAllowRule))
    }

    /// Enforces the supplied policy again before launch. The executable and root must
    /// be absolute. The root sets the working directory and does not isolate the process.
    /// To wait for cleanup after cancellation, cancel the token and keep awaiting this call.
    pub async fn run(
        self,
        root: &Path,
        policy: PermissionPolicy,
        confirmation: Confirmation,
        cancellation: CancellationToken,
    ) -> Result<ExecOutcome, ProcessError> {
        self.run_with_output(root, policy, confirmation, cancellation, None)
            .await
    }

    pub async fn run_with_output(
        self,
        root: &Path,
        policy: PermissionPolicy,
        confirmation: Confirmation,
        cancellation: CancellationToken,
        mirrors: Option<(&mut OutputMirror<'_>, &mut OutputMirror<'_>)>,
    ) -> Result<ExecOutcome, ProcessError> {
        let decision = Self::permission(policy);
        agentor_diagnostics::info!(event = "local_command_permission", ?decision, mode = ?policy.mode(), confirmed = confirmation == Confirmation::Approved);
        match decision {
            PermissionDecision::Deny(reason) => return Err(ProcessError::Denied(reason)),
            PermissionDecision::RequireConfirmation(reason)
                if confirmation != Confirmation::Approved =>
            {
                return Err(ProcessError::ConfirmationRequired(reason));
            }
            PermissionDecision::Allow | PermissionDecision::RequireConfirmation(_) => {}
        }

        // PTYs use separate nonblocking admission so their control calls
        // cannot get stuck behind a saturated command queue.
        let _slot = tokio::select! {
            biased;
            () = cancellation.cancelled() => return Ok(ExecOutcome {
                termination: ExecTermination::Cancelled,
                status: None,
                stdout: Default::default(),
                stderr: Default::default(),
                elapsed: std::time::Duration::ZERO,
            }),
            Ok(slot) = PIPE_COMMAND_SLOTS.acquire() => slot,
        };
        Ok(self
            .output
            .run(
                ExecRequest {
                    program: self.program,
                    args: self.args,
                    current_dir: Some(root.to_owned()),
                    timeout: None,
                    output_limit: OUTPUT_LIMIT,
                },
                cancellation,
                mirrors,
            )
            .await?)
    }
}

/// Authorizes an explicit session command before recording its launch.
pub async fn run_prepared(
    prepared: PreparedLocalCommand,
    scope: Option<&ExternalActions>,
    kind: ExternalActionKind,
    cancellation: CancellationToken,
) -> Result<ExecOutcome, PermissionError> {
    let command = prepared.authorize(&cancellation).await?;
    let attempt = scope
        .map(|scope| scope.begin(kind, CommandExecution::Foreground, None))
        .transpose()
        .map_err(ProcessError::from)?;
    run_authorized(command, cancellation, attempt).await
}

pub async fn run_authorized(
    command: AuthorizedLocalCommand,
    cancellation: CancellationToken,
    attempt: Option<ExternalActionAttempt>,
) -> Result<ExecOutcome, PermissionError> {
    run_authorized_retained(command, cancellation, attempt, None)
        .await
        .0
}

pub struct RetainedDiagnostics {
    pub attempt_id: AttemptNumber,
    pub stdout: Result<SavedStream, String>,
    pub stderr: Result<SavedStream, String>,
}

pub struct SavedStream {
    pub bytes: u64,
    pub complete: bool,
}

pub async fn run_authorized_retained(
    command: AuthorizedLocalCommand,
    cancellation: CancellationToken,
    attempt: Option<ExternalActionAttempt>,
    live: Option<LiveCapture<'_>>,
) -> (
    Result<ExecOutcome, PermissionError>,
    Option<RetainedDiagnostics>,
) {
    let Some(mut attempt) = attempt else {
        return (command.run(cancellation, None).await, None);
    };
    let attempt_id = attempt.number();
    let monitor = command.output();
    let slot = spool::slot(&cancellation).await;
    match slot.and_then(|slot| spool::SpoolWriter::pair(spool::COMMAND_CAP, Some(slot))) {
        Ok((mut stdout, mut stderr)) => {
            let registration = live.as_ref().map(|live| {
                let entry = live.outputs.register(attempt_id, &stdout, &stderr);
                if let Some(id) = live.attempt {
                    let _ = id.set(attempt_id);
                }
                entry
            });
            let mut out = OutputMirror {
                writer: &mut stdout,
                error: None,
            };
            let mut err = OutputMirror {
                writer: &mut stderr,
                error: None,
            };
            let outcome = command.run(cancellation, Some((&mut out, &mut err))).await;
            let recorded = record_command_result(&mut attempt, &outcome, monitor.reason()).await;
            let out_error = out.error;
            let err_error = err.error;
            let out_complete = outcome.as_ref().is_ok_and(|o| o.stdout.reached_eof);
            let err_complete = outcome.as_ref().is_ok_and(|o| o.stderr.reached_eof);
            let ((stdout, out_error), (stderr, err_error)) = tokio::join!(
                stdout.seal(out_complete, out_error),
                stderr.seal(err_complete, err_error),
            );
            let saved = tokio::task::spawn_blocking(move || {
                let stdout = retain_spool(&mut attempt, "stdout", stdout, out_error);
                let stderr = retain_spool(&mut attempt, "stderr", stderr, err_error);
                drop(registration);
                (stdout, stderr)
            })
            .await;
            let (stdout, stderr) = saved.unwrap_or_else(|error| {
                let error = ProcessError::DiagnosticTask(error).to_string();
                (Err(error.clone()), Err(error))
            });
            (
                recorded.and(outcome),
                Some(RetainedDiagnostics {
                    attempt_id,
                    stdout,
                    stderr,
                }),
            )
        }
        Err(error) => {
            if let Some(id) = live.and_then(|live| live.attempt) {
                let _ = id.set(attempt_id);
            }
            let reason = format!("cannot spool diagnostic output: {error}");
            let outcome = command.run(cancellation, None).await;
            let recorded = record_command_result(&mut attempt, &outcome, monitor.reason()).await;
            (
                recorded.and(outcome),
                Some(RetainedDiagnostics {
                    attempt_id,
                    stdout: Err(reason.clone()),
                    stderr: Err(reason),
                }),
            )
        }
    }
}

async fn record_command_result(
    attempt: &mut ExternalActionAttempt,
    outcome: &Result<ExecOutcome, PermissionError>,
    reason: Option<&str>,
) -> Result<(), PermissionError> {
    let status = outcome
        .as_ref()
        .map_or(ExternalActionStatus::Failed, action_status_from_exec);
    // Retry only saving the outcome, never the already executed command.
    attempt
        .persist_command(status, reason)
        .await
        .map_err(|source| {
            ProcessError::UnrecordedOutcome {
                attempt: attempt.number(),
                observed: status,
                source,
            }
            .into()
        })
}

fn retain_spool(
    attempt: &mut ExternalActionAttempt,
    stream: &str,
    spool: spool::SealedSpool,
    capture_error: Option<std::io::Error>,
) -> Result<SavedStream, String> {
    let complete = spool.complete;
    let bytes = attempt
        .retain_diagnostic(stream, complete, spool)
        .map_err(|e| e.to_string())?;
    if let Some(error) = capture_error {
        agentor_diagnostics::warn!(event = "diagnostic_spool_incomplete", attempt_id = attempt.number(), stream, %error);
    }
    Ok(SavedStream { bytes, complete })
}

fn shell_flags(name: &OsStr, _interactive: bool) -> Option<&'static [&'static str]> {
    #[cfg(unix)]
    if name == "sh" || name == "bash" || name == "zsh" {
        // End option parsing even when the script begins with a hyphen.
        return Some(&["-c", "--"]);
    }
    #[cfg(windows)]
    if name.eq_ignore_ascii_case("powershell.exe") || name.eq_ignore_ascii_case("pwsh.exe") {
        return Some(if _interactive {
            &["-NoProfile", "-Command"]
        } else {
            &["-NoProfile", "-NonInteractive", "-Command"]
        });
    }
    #[cfg(not(any(unix, windows)))]
    let _ = name;
    None
}

#[cfg(test)]
mod tests {
    use agentor_core::{DeletionPolicy, PermissionMode, WorkspaceTrust};

    use super::*;

    #[tokio::test]
    async fn pipe_admission_waits_without_launching_and_can_be_cancelled()
    -> Result<(), Box<dyn std::error::Error>> {
        let deadline = std::time::Duration::from_secs(8);
        let slots = tokio::time::timeout(deadline, PIPE_COMMAND_SLOTS.acquire_many(5)).await??;
        let cancel = CancellationToken::new();
        let command =
            LocalCommand::direct(PathBuf::from("invalid relative executable"), Vec::new());
        let run = command.run(
            Path::new("unused working directory"),
            PermissionPolicy::new(
                PermissionMode::Bypass,
                DeletionPolicy::Deny,
                WorkspaceTrust::Undecided,
            ),
            Confirmation::NotProvided,
            cancel.clone(),
        );
        tokio::pin!(run);
        assert!(futures_util::poll!(&mut run).is_pending());
        cancel.cancel();
        let outcome = tokio::time::timeout(deadline, run).await??;
        assert_eq!(outcome.termination, ExecTermination::Cancelled);
        assert!(outcome.status.is_none());
        drop(slots);
        Ok(())
    }

    #[tokio::test]
    async fn confirmation_cannot_override_denial_and_unconfirmed_commands_do_not_launch() {
        let policy = PermissionPolicy::new(
            PermissionMode::ReadOnly,
            DeletionPolicy::Deny,
            WorkspaceTrust::Undecided,
        );
        let command = || LocalCommand::direct(PathBuf::from("unused executable"), Vec::new());
        let root = Path::new("unused working directory");
        assert!(matches!(
            command()
                .run(
                    root,
                    policy,
                    Confirmation::Approved,
                    CancellationToken::new()
                )
                .await,
            Err(ProcessError::Denied(DenialReason::ReadOnly))
        ));
        assert!(matches!(
            command()
                .run(
                    root,
                    policy.with_mode(PermissionMode::ReadWrite),
                    Confirmation::NotProvided,
                    CancellationToken::new(),
                )
                .await,
            Err(ProcessError::ConfirmationRequired(
                ConfirmationReason::LocalCommand
            ))
        ));
    }
}
