//! Workspace, provider, and session services for embedding Agentor.
//!
//! Use `agentor_protocol::Progress` for in-process observations. Provider
//! calls, engine events and the dispatcher are not part of the client API.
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
//! use agentor_runtime::tools::Dispatcher;
//! ```

pub mod agents;
pub mod application;
pub mod auth;
pub mod background;
mod bootstrap;
pub mod compaction;
pub mod coordination;
mod execution;
mod model_catalog;
mod pending_input;
pub use pending_input::{InputKind, PendingInput, PendingMessage};
pub mod file_history;
pub mod file_operations;
pub mod git_startup_apply;
pub mod git_startup_check;
pub mod git_summary;
pub mod goal;
pub mod headless;
pub mod hooks_check;
mod instructions;
pub mod interactive;
pub mod isolated;
mod journal;
mod local_toml;
pub mod mcp_check;
pub mod media;
pub mod memory;
mod memory_capture;
pub mod permissions;
pub mod process;
pub mod project_data;
pub mod project_map;
mod project_memory;
mod provider_setup;
mod restored_transcript;
mod runtime;
pub mod saved_sessions;
pub mod snapshot_preview;
mod supervisor;
pub use supervisor::{OperationSnapshot, OperationState};
mod skill_commands;
pub mod task_control;
pub mod tasks;
pub mod team;
#[cfg(feature = "test-support")]
pub mod test_support;
mod text_generation;
mod tools;
pub mod workflow;
pub mod workflow_check;
pub mod workflow_control;

pub use agentor_core::{CompactionClearOutcome, ContextReport};
pub use agentor_model::{CancellationToken, TokenUsage};
pub use agentor_protocol::{PermissionOperation, PermissionResponse};
pub use agentor_tools::Workspace;
pub use agentor_workspace::{SnapshotPath, WorkspaceRoot};
pub use bootstrap::{BootstrapOptions, SetupError, inspect_prompt};
use bootstrap::{Setup, bootstrap, bootstrap_configured};
pub use instructions::{PROMPT_LICENSES, PromptInspection, PromptSectionInfo, PromptSource};
pub use restored_transcript::{RestoredEntry, RestoredTool, RestoredTranscript};
pub use runtime::{
    CommandId, CommandResult, DeletionPolicy, PermissionMode, PermissionPolicy, QueryResult,
    RunningTurn, Runtime, RuntimeError, SessionCommand, SessionHandle, SessionId,
    SessionInstanceId, SessionLocalCommand, SessionOptions, SessionQuery, SessionSubscription,
    SessionUpdate, WorkerActivity, WorkerTool, WorkspaceTrust,
};
pub use skill_commands::{format_skill_list, parse_skill_command};
pub use tools::{ParseAnswerError, parse_answer, read_only_policy};
