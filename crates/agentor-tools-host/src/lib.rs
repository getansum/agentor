//! Tool catalog and dispatch host. This crate answers one question: which tools
//! are available in this context, and how is a call executed with a policy
//! check, a confirmation and a recorded effect?
//!
//! The [`Dispatcher`] owns the per-turn tool state: the operation supervisor,
//! the process registry, the MCP client, the language server, embeddings, the
//! team mailbox, local memory and the file-history opt-in. Everything that
//! belongs to a session runtime — delegation to workers, MCP discovery, the
//! goal tool — is supplied through the `Host*` traits in [`host`] and
//! implemented by `agentor-runtime`. The crate never runs a model turn.

pub mod host;
pub mod media;
pub mod memory;
pub(crate) mod memory_capture;
pub mod next_model;
pub mod project_map;
pub mod project_memory;
pub mod settings;
pub mod text_generation;
pub mod tools;

pub use host::{
    BoardRequest, DelegationError, HostDelegation, HostGoalTool, HostMcpConfig, HostSettings,
    PublishRequest, TrackedTurn, WorkerStatus,
};
pub use media::MediaStore;
pub use project_map::{ProjectMapError, build as project_map};
pub use tools::{
    AgentMailbox, Dispatcher, HistoryDispatchError, HistoryRecording, ParseAnswerError,
    SetPermissionModeError, ToolOutput, parse_answer, read_only_policy,
};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reexports_match_the_module_paths() {
        let _: fn(&std::path::Path) -> _ = MediaStore::new;
        let _: fn(&agentor_tools::Workspace, _) -> _ = project_map;
        let _: fn() -> _ = read_only_policy;
    }
}
