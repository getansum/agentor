//! Workspace, provider, and session services for embedding Agentor.
//!
//! A client follows a session through [`SessionHandle::subscribe`]. Provider
//! calls and engine events are not part of the client API. The dispatcher is
//! re-exported for the runtime's own fixtures; its dispatch outcomes stay
//! private to the tool host.
//!
//! ```compile_fail
//! use agentor_runtime::ToolCall;
//! ```
//! ```compile_fail
//! use agentor_runtime::TurnEvent;
//! ```
//! ```compile_fail
//! use agentor_runtime::SessionError;
//! ```
//! ```compile_fail
//! use agentor_runtime::tools::Dispatched;
//! ```

pub mod application;
pub mod auth;
pub mod background;
mod bootstrap;
pub mod compaction;
mod execution;
pub mod file_mentions;
pub mod file_operations;
pub mod goal;
pub mod headless;
pub mod hooks_check;
mod instructions;
pub mod interactive;
pub mod isolated;
mod model_catalog;
pub mod operator_commands;
mod team_host;
mod tools_host;
/// Local execution moved to `agentor-executor`; the module paths stay available.
pub use agentor_executor as executor;
pub use agentor_executor::{
    OperationSnapshot, OperationState, command as process, permissions, supervisor,
};
pub use agentor_session_store as session_store;
pub use agentor_session_store::{
    ExternalAction, ExternalActionKind, ExternalActionStatus, InputKind, PendingInput,
    PendingMessage,
};
/// File history and snapshot publication moved to `agentor-workspace-change`;
/// the module paths stay available.
pub use agentor_workspace_change as workspace_change;
pub use agentor_workspace_change::{
    HistoryOptions, HistoryRecording, HistoryRecordingError, file_history, git_startup_apply,
    git_startup_check, git_summary, snapshot_preview,
};
mod local_toml;
pub mod mcp_check;
/// Tool catalog, dispatch, media, local memory and project recall moved to
/// `agentor-tools-host`; the module paths stay available.
pub use agentor_tools_host::{media, memory, project_map, project_memory, text_generation, tools};
pub mod project_data;
mod provider_setup;
mod runtime;
pub mod settings;
mod situation;
pub use agentor_session_store::saved_sessions;
#[cfg(all(test, any(windows, target_os = "linux", target_os = "macos")))]
mod attempt_tests;
mod skill_commands;
pub mod task_control;
pub mod tasks;
#[cfg(any(test, feature = "test-support"))]
pub mod test_support;
pub mod workflow;
pub mod workflow_check;
pub mod workflow_control;

pub use agentor_core::{CompactionClearOutcome, ContextReport};
pub use agentor_model::{CancellationToken, TokenUsage};
pub use agentor_protocol::{
    AccessMode, ClientKind, ControlMode, ModelProposal, ModelSelection, ModelSource,
    PermissionOperation, PermissionResponse, ProposalDecision, ProposalError, ProposalId,
    ProposalStatus, SessionProjection, SessionRole, SessionScope, SettingChanged, SettingError,
    SettingForecast, SettingKey, SettingPreview, SettingProposal, SettingRequest, SettingState,
    StaleReason,
};
pub use agentor_storage::InvalidSessionId;
/// Background workers, the local team and managed coding turns moved to
/// `agentor-team`; the module paths stay available.
pub use agentor_team::agents;
pub use agentor_team::coordination::*;
pub use agentor_team::team;
pub use agentor_team::{
    AgentError, AgentSummary, AgentView, Coordination, CoordinationError, LocalTeam, LocalTeamError,
};
pub use agentor_tools::Workspace;
pub use agentor_workspace::{SnapshotPath, WorkspaceRoot};
pub use bootstrap::{BootstrapOptions, SetupError, inspect_prompt};
use bootstrap::{Setup, bootstrap, bootstrap_configured};
pub use instructions::{PROMPT_LICENSES, PromptInspection, PromptSectionInfo, PromptSource};
pub mod coordination {
    pub use agentor_team::coordination::*;
}
pub use runtime::{
    CommandId, CommandResult, DeletionPolicy, PermissionMode, PermissionPolicy, RunningTurn,
    Runtime, RuntimeError, SessionCommand, SessionHandle, SessionId, SessionInstanceId,
    SessionLocalCommand, SessionOptions, SessionSubscription, WorkspaceTrust,
};
pub use skill_commands::{format_skill_list, parse_skill_command};
pub use tools::{ParseAnswerError, parse_answer, read_only_policy};

#[cfg(test)]
mod coordination_tests;
#[cfg(test)]
mod decomposition_tests;
