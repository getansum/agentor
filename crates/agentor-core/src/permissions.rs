use std::ffi::OsString;
use std::path::PathBuf;

/// Permission mode for actions in the current dialogue.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PermissionMode {
    ReadOnly,
    ReadWrite,
    Bypass,
}

/// How Read/Write handles deletion inside the project.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DeletionPolicy {
    Allow,
    RequireConfirmation,
    Deny,
}

/// The user's trust decision for the workspace, independent of permission mode.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WorkspaceTrust {
    Undecided,
    Trusted,
    Untrusted,
}

/// The result of the caller's allow-rule check for this exact invocation.
/// Use [`CommandAllowRule::check`] when comparing a remembered rule.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CommandRule {
    NoAllowRule,
    MatchedAllowRule,
}

/// A command invocation in a specific working directory.
///
/// The caller supplies the effective absolute paths for the working directory
/// and the executable (including the shell). Construction only checks that the
/// paths are absolute. It does not resolve aliases, consult `PATH`, or check that
/// a path exists. The matcher compares the exact native spelling of each path.
///
/// A path is not a filesystem object identity. The caller must establish the
/// targets at approval and ensure they remain the same through launch, including
/// across symlink changes or path replacement. It must also ensure the compared
/// invocation is the one to be executed and that its authorization covers launch
/// settings outside this contract (such as environment and shell flags). If the
/// caller cannot establish this, it must not use the match to skip confirmation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommandInvocation {
    working_directory: OsString,
    command: LocalCommand,
}

// Store native strings so equality never uses Path's component normalization.
#[derive(Clone, Debug, PartialEq, Eq)]
enum LocalCommand {
    Exec {
        program: OsString,
        args: Vec<OsString>,
    },
    Shell {
        shell: OsString,
        script: OsString,
    },
}

/// A command invocation was supplied with a non-absolute path.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum CommandInvocationError {
    #[error("command working directory must be absolute")]
    WorkingDirectoryNotAbsolute,
    #[error("command executable must be absolute")]
    ExecutableNotAbsolute,
}

impl CommandInvocation {
    /// Describe a direct invocation with its full, ordered argument vector.
    pub fn exec(
        working_directory: PathBuf,
        program: PathBuf,
        args: Vec<OsString>,
    ) -> Result<Self, CommandInvocationError> {
        use CommandInvocationError::{ExecutableNotAbsolute, WorkingDirectoryNotAbsolute};

        Ok(Self {
            working_directory: absolute_path(working_directory, WorkingDirectoryNotAbsolute)?,
            command: LocalCommand::Exec {
                program: absolute_path(program, ExecutableNotAbsolute)?,
                args,
            },
        })
    }

    /// Describe a shell invocation with its full, unparsed script.
    pub fn shell(
        working_directory: PathBuf,
        shell: PathBuf,
        script: OsString,
    ) -> Result<Self, CommandInvocationError> {
        use CommandInvocationError::{ExecutableNotAbsolute, WorkingDirectoryNotAbsolute};

        Ok(Self {
            working_directory: absolute_path(working_directory, WorkingDirectoryNotAbsolute)?,
            command: LocalCommand::Shell {
                shell: absolute_path(shell, ExecutableNotAbsolute)?,
                script,
            },
        })
    }
}

fn absolute_path(
    path: PathBuf,
    error: CommandInvocationError,
) -> Result<OsString, CommandInvocationError> {
    if !path.is_absolute() {
        return Err(error);
    }
    Ok(path.into_os_string())
}

/// An explicit allow rule for one exact command invocation.
///
/// The caller owns the approval; constructing a rule does not grant permission.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommandAllowRule {
    approved: CommandInvocation,
}

impl CommandAllowRule {
    pub fn new(approved: CommandInvocation) -> Self {
        Self { approved }
    }

    /// Compare the invocation with this rule by literal equality. No wildcard,
    /// prefix, or normalization is applied to any field.
    /// Pass the result to [`PermissionAction::RunLocalCommand`] for evaluation.
    #[must_use]
    pub fn check(&self, invocation: &CommandInvocation) -> CommandRule {
        if self.approved == *invocation {
            CommandRule::MatchedAllowRule
        } else {
            CommandRule::NoAllowRule
        }
    }
}

/// An action classified by the caller before evaluation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PermissionAction {
    ReadProject,
    /// Create, edit or move files within the project.
    WriteProject,
    DeleteProject,
    /// Run a local command without isolation via `shell` or `exec`.
    RunLocalCommand(CommandRule),
    /// Activate executable project settings, such as hooks, MCP startup or automation.
    /// Any local command triggered by those settings needs its own command decision.
    ActivateExecutableSettings,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConfirmationReason {
    ProjectDeletion,
    LocalCommand,
    WorkspaceTrust,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DenialReason {
    ReadOnly,
    DeletionPolicy,
    UntrustedWorkspace,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[must_use]
pub enum PermissionDecision {
    Allow,
    RequireConfirmation(ConfirmationReason),
    Deny(DenialReason),
}

/// A snapshot of the caller's mode, deletion setting and workspace trust.
///
/// The caller owns these settings and is responsible for classifying the action,
/// validating its actual target, and enforcing the decision. For commands, the
/// caller must check the rule against the actual tool and invocation; an `exec`
/// allow rule does not imply permission for a `shell` command. Re-evaluate with
/// current inputs before execution if the action or settings can change while queued.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PermissionPolicy {
    mode: PermissionMode,
    deletion: DeletionPolicy,
    trust: WorkspaceTrust,
}

impl PermissionPolicy {
    pub fn new(mode: PermissionMode, deletion: DeletionPolicy, trust: WorkspaceTrust) -> Self {
        Self {
            mode,
            deletion,
            trust,
        }
    }

    pub fn mode(self) -> PermissionMode {
        self.mode
    }

    pub fn workspace_trust(self) -> WorkspaceTrust {
        self.trust
    }

    /// Change trust without granting writes or relaxing deletion policy.
    pub fn with_workspace_trust(self, trust: WorkspaceTrust) -> Self {
        Self { trust, ..self }
    }

    /// Change the dialogue mode while keeping workspace trust and deletion settings.
    pub fn with_mode(self, mode: PermissionMode) -> Self {
        Self { mode, ..self }
    }

    /// Evaluate the action without performing it or changing permissions.
    pub fn evaluate(&self, action: PermissionAction) -> PermissionDecision {
        use PermissionAction::*;
        use PermissionDecision::*;

        match (self.mode, action) {
            (_, ActivateExecutableSettings) => match self.trust {
                WorkspaceTrust::Undecided => {
                    RequireConfirmation(ConfirmationReason::WorkspaceTrust)
                }
                WorkspaceTrust::Trusted => Allow,
                WorkspaceTrust::Untrusted => Deny(DenialReason::UntrustedWorkspace),
            },
            (_, ReadProject)
            | (PermissionMode::Bypass, WriteProject | DeleteProject | RunLocalCommand(_)) => Allow,
            (PermissionMode::ReadOnly, WriteProject | DeleteProject | RunLocalCommand(_)) => {
                Deny(DenialReason::ReadOnly)
            }
            (
                PermissionMode::ReadWrite,
                WriteProject | RunLocalCommand(CommandRule::MatchedAllowRule),
            ) => Allow,
            (PermissionMode::ReadWrite, RunLocalCommand(CommandRule::NoAllowRule)) => {
                RequireConfirmation(ConfirmationReason::LocalCommand)
            }
            (PermissionMode::ReadWrite, DeleteProject) => match self.deletion {
                DeletionPolicy::Allow => Allow,
                DeletionPolicy::RequireConfirmation => {
                    RequireConfirmation(ConfirmationReason::ProjectDeletion)
                }
                DeletionPolicy::Deny => Deny(DenialReason::DeletionPolicy),
            },
        }
    }
}

#[cfg(test)]
mod command_rule_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use PermissionAction::*;
    use PermissionDecision::*;
    use PermissionMode::*;
    use WorkspaceTrust::*;

    #[test]
    fn project_and_command_matrix_is_independent_of_workspace_trust() {
        let read_only = Deny(DenialReason::ReadOnly);
        let cases = [
            (ReadProject, [Allow, Allow, Allow]),
            (WriteProject, [read_only, Allow, Allow]),
            (
                RunLocalCommand(CommandRule::NoAllowRule),
                [
                    read_only,
                    RequireConfirmation(ConfirmationReason::LocalCommand),
                    Allow,
                ],
            ),
            (
                RunLocalCommand(CommandRule::MatchedAllowRule),
                [read_only, Allow, Allow],
            ),
        ];

        for trust in [Undecided, Trusted, Untrusted] {
            for (action, decisions) in cases {
                for (mode, expected) in [ReadOnly, ReadWrite, Bypass].into_iter().zip(decisions) {
                    let policy = PermissionPolicy::new(mode, DeletionPolicy::Deny, trust);
                    assert_eq!(
                        policy.evaluate(action),
                        expected,
                        "{mode:?}, {action:?}, {trust:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn deletion_setting_applies_only_in_read_write() {
        let cases = [
            (DeletionPolicy::Allow, Allow),
            (
                DeletionPolicy::RequireConfirmation,
                RequireConfirmation(ConfirmationReason::ProjectDeletion),
            ),
            (DeletionPolicy::Deny, Deny(DenialReason::DeletionPolicy)),
        ];

        for trust in [Undecided, Trusted, Untrusted] {
            for (deletion, read_write) in cases {
                for (mode, expected) in [
                    (ReadOnly, Deny(DenialReason::ReadOnly)),
                    (ReadWrite, read_write),
                    (Bypass, Allow),
                ] {
                    let policy = PermissionPolicy::new(mode, deletion, trust);
                    assert_eq!(
                        policy.evaluate(DeleteProject),
                        expected,
                        "{mode:?}, {deletion:?}, {trust:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn executable_settings_require_workspace_trust_in_every_mode() {
        let cases = [
            (
                Undecided,
                RequireConfirmation(ConfirmationReason::WorkspaceTrust),
            ),
            (Trusted, Allow),
            (Untrusted, Deny(DenialReason::UntrustedWorkspace)),
        ];

        for mode in [ReadOnly, ReadWrite, Bypass] {
            for (trust, expected) in cases {
                let policy = PermissionPolicy::new(mode, DeletionPolicy::Allow, trust);
                assert_eq!(
                    policy.evaluate(ActivateExecutableSettings),
                    expected,
                    "{mode:?}, {trust:?}"
                );
            }
        }
    }
}
