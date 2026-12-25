//! Local execution with policy checks: commands, permission prompts, the
//! operation supervisor and the durable outcome of every launched command.
//!
//! The executor never runs a model or a tool. It answers one question: given a
//! policy and a confirmation, may this local command run, and what happened to
//! it? Outcomes are recorded through `agentor-session-store` when the caller binds
//! an [`ExternalActions`] scope.

pub mod command;
pub mod permissions;
pub mod supervisor;

pub use command::{
    Confirmation, ExternalActionKind, LocalCommand, LocalExecError, ProcessError, UnsupportedShell,
    action_status_from_exec, action_status_from_termination,
};
pub use permissions::{PermissionError, PermissionRequests, PermissionSubscription, ProjectRules};
pub use supervisor::{Operation, OperationSnapshot, OperationState, Supervisor};

pub use agentor_session_store::{ExternalActionError, ExternalActions};
pub use command::{CancellationToken, ExecOutcome, ExecTermination};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reexports_match_the_module_paths() {
        let _: fn(&ExecOutcome) -> _ = command::action_status_from_exec;
        let _: fn(&ExecOutcome) -> _ = action_status_from_exec;
    }
}
