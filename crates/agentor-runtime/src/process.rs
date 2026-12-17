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
use agentor_process::{ExecRequest, exec};
use thiserror::Error;

use crate::{
    journal::{ExternalActionAttempt, ExternalActionStatus, ExternalActions},
    permissions::{AuthorizedLocalCommand, PermissionError, PreparedLocalCommand},
};
use agentor_protocol::CommandExecution;

pub use crate::journal::{ExternalActionError, ExternalActionKind};
pub use agentor_process::{CancellationToken, ExecOutcome, ExecTermination, LocalExecError};

const OUTPUT_LIMIT: usize = 64 * 1024;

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
}

#[derive(Debug, Error)]
#[error("unsupported shell executable name")]
pub struct UnsupportedShell;

/// An executable and its ordered arguments, including the platform-specific
/// options when constructed from an explicit shell and script.
pub struct LocalCommand {
    program: PathBuf,
    args: Vec<OsString>,
    kind: ExternalActionKind,
}

impl LocalCommand {
    pub fn direct(program: PathBuf, args: Vec<OsString>) -> Self {
        Self {
            program,
            args,
            kind: ExternalActionKind::Exec,
        }
    }

    /// Selects flags by the supplied basename without resolving aliases or symlinks.
    pub fn shell(program: PathBuf, script: OsString) -> Result<Self, UnsupportedShell> {
        Self::shell_command(program, script, false)
    }

    pub(crate) fn shell_command(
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

    pub(crate) fn action_kind(&self) -> ExternalActionKind {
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
        let decision = Self::permission(policy);
        tracing::info!(event = "local_command_permission", ?decision, mode = ?policy.mode(), confirmed = confirmation == Confirmation::Approved);
        match decision {
            PermissionDecision::Deny(reason) => return Err(ProcessError::Denied(reason)),
            PermissionDecision::RequireConfirmation(reason)
                if confirmation != Confirmation::Approved =>
            {
                return Err(ProcessError::ConfirmationRequired(reason));
            }
            PermissionDecision::Allow | PermissionDecision::RequireConfirmation(_) => {}
        }

        Ok(exec(
            ExecRequest {
                program: self.program,
                args: self.args,
                current_dir: Some(root.to_owned()),
                timeout: None,
                output_limit: OUTPUT_LIMIT,
            },
            cancellation,
        )
        .await?)
    }
}

/// Authorizes an explicit session command before journaling its launch.
pub(crate) async fn run_prepared(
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

pub(crate) async fn run_authorized(
    command: AuthorizedLocalCommand,
    cancellation: CancellationToken,
    attempt: Option<ExternalActionAttempt>,
) -> Result<ExecOutcome, PermissionError> {
    let outcome = command.run(cancellation).await;
    if let Some(attempt) = attempt {
        let status = outcome.as_ref().map_or(
            ExternalActionStatus::Failed,
            ExternalActionStatus::from_exec,
        );
        attempt.finish(status).map_err(ProcessError::from)?;
    }
    outcome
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
