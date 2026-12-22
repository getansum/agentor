//! Services that the session runtime supplies to the tool host. Each trait is
//! narrow and object-safe; `agentor-runtime` implements them, so this crate
//! never imports a session, a worker or a bootstrap.

use std::{
    error::Error,
    fmt::Display,
    future::Future,
    path::{Path, PathBuf},
    pin::Pin,
    sync::Arc,
};

use agentor_agents::AgentInstanceId;
use agentor_core::PermissionPolicy;
use agentor_journal::ExternalActions;
use agentor_model::ToolDefinition;
use agentor_protocol::SessionSnapshot;
use agentor_tools::Workspace;
use futures_util::future::{BoxFuture, Shared};
use serde_json::Value;

use crate::tools::Supervisor;

/// The one tool the host keeps because it owns goals: `session_goal`.
pub trait HostGoalTool: Send + Sync {
    /// The catalog entry for the current session. `source_reports` selects the
    /// guidance for read-only workers that report sources instead of checks.
    fn definition(&self, source_reports: bool) -> ToolDefinition;
}

/// Delegation to background workers. The implementation owns the worker
/// sessions and the team board; this crate only routes model requests.
pub trait HostDelegation: Send + Sync {
    /// The concrete host, for runtimes that need their typed delegation back.
    fn as_any(&self) -> &dyn std::any::Any;

    /// The coordinator mailbox of the automatic research board, created on
    /// first use. `None` when delegation is not automatic.
    fn automatic_mailbox(&self) -> Option<crate::tools::AgentMailbox>;

    /// Whether workers are opened automatically from the session bootstrap.
    fn is_automatic(&self) -> bool;
    /// Whether implementation workers may use the project journal.
    fn project_journal(&self) -> bool;
    /// Worker profiles the session loaded, if any.
    fn profiles(&self) -> Vec<String>;

    /// Starts a worker as described by the parsed `agent_start` request.
    fn start(
        &self,
        workspace: &Workspace,
        policy: PermissionPolicy,
        request: agentor_tools::builtin::delegation::Start,
        journal: Option<(&ExternalActions, &str)>,
    ) -> Result<(), DelegationError>;

    /// The work item of a live coding worker, for the `agent_start` result.
    fn worker_work(&self, id: &AgentInstanceId) -> Option<Value>;
    /// `(agent name, phase)` of every live worker, for `team_board`.
    fn worker_phases(&self) -> Vec<(String, SessionPhase)>;
    /// `(agent name, supervisor)` of every live worker, for waits.
    fn worker_monitors(&self) -> Vec<(Option<String>, Supervisor)>;
    /// Operation progress of one live worker, for `agent_status`.
    fn worker_progress(&self, id: &str) -> Option<Value>;
    /// The pending turn of a worker, for `session_yield { agent_id }`.
    fn tracked_turn(&self, id: &AgentInstanceId) -> Result<Option<TrackedTurn>, DelegationError>;

    /// One status page for a worker: the live snapshot when it is open, or a
    /// typed error when the host cannot reach it.
    fn status<'a>(
        &'a self,
        id: &'a AgentInstanceId,
    ) -> Pin<Box<dyn Future<Output = Result<WorkerStatus, DelegationError>> + Send + 'a>>;

    /// Like [`Self::status`], but blocks until the worker's current turn has
    /// finished, so the answer carries the completion receipt.
    fn wait<'a>(
        &'a self,
        id: &'a AgentInstanceId,
    ) -> Pin<Box<dyn Future<Output = Result<WorkerStatus, DelegationError>> + Send + 'a>>;

    /// Cancels a worker's current turn.
    fn cancel<'a>(
        &'a self,
        id: &'a AgentInstanceId,
    ) -> Pin<Box<dyn Future<Output = Result<(), DelegationError>> + Send + 'a>>;

    /// Reviews a worker's checkout at `path`.
    fn diff(
        &self,
        id: &AgentInstanceId,
        workspace: &Workspace,
        policy: PermissionPolicy,
        scope: &ExternalActions,
        path: &str,
        offset: usize,
    ) -> Result<Value, DelegationError>;

    /// Publishes the worker's changes into the coordinator workspace. The
    /// host prepares one plan, asks `permissions` to approve every file the
    /// plan deletes (when the policy requires it), and publishes that same
    /// plan. `request.cancellation` covers the approval wait, not the
    /// publication.
    fn publish<'a>(
        &'a self,
        request: PublishRequest<'a>,
    ) -> Pin<Box<dyn Future<Output = Result<Value, DelegationError>> + Send + 'a>>;

    /// Accepts a submitted implementation worker.
    fn accept(
        &self,
        id: &AgentInstanceId,
        workspace: &Workspace,
        policy: PermissionPolicy,
        scope: &ExternalActions,
        reviewed_revision: Option<&str>,
        additional_paths: Vec<String>,
    ) -> Result<Value, DelegationError>;

    /// Returns a stopped assignment to the board.
    fn rework(
        &self,
        item: &str,
        id: &AgentInstanceId,
        workspace: &Workspace,
        policy: PermissionPolicy,
        scope: &ExternalActions,
    ) -> Result<Value, DelegationError>;

    /// The saved work item of a worker, for `agent_status` and `agent_cancel`.
    fn saved_worker(
        &self,
        id: &AgentInstanceId,
        workspace: &Workspace,
        policy: PermissionPolicy,
        scope: &ExternalActions,
    ) -> Option<Value>;

    /// The checkout to remove for `agent_cleanup`.
    fn cleanup_target(
        &self,
        id: &AgentInstanceId,
        workspace: &Workspace,
        policy: PermissionPolicy,
        scope: &ExternalActions,
    ) -> Result<PathBuf, DelegationError>;
    /// Removes the checkout after the operator approved it.
    fn cleanup(
        &self,
        id: &AgentInstanceId,
        workspace: &Workspace,
        policy: PermissionPolicy,
        scope: &ExternalActions,
        checkout: &Path,
    ) -> Result<Value, DelegationError>;

    /// Board operations that need no worker: accept research, add an item.
    fn board(&self, request: BoardRequest<'_>) -> Result<Value, DelegationError>;
}

/// One publication request, as parsed from `agent_publish`.
pub struct PublishRequest<'a> {
    pub id: &'a AgentInstanceId,
    pub workspace: &'a Workspace,
    pub policy: PermissionPolicy,
    pub scope: &'a ExternalActions,
    pub additional_paths: Vec<String>,
    pub resolutions: Vec<agentor_tools::builtin::delegation::Resolution>,
    /// The queue that asks the operator to approve deletions, when the host has one.
    pub permissions: Option<&'a agentor_executor::permissions::PermissionRequests>,
    /// Covers the approval wait only; an approved publication runs to completion.
    pub cancellation: &'a agentor_model::CancellationToken,
}

/// Board operations routed through the host because the team is its state.
pub enum BoardRequest<'a> {
    AcceptResearch {
        item: &'a str,
        id: &'a str,
    },
    Add {
        id: String,
        expected_result: String,
        dependencies: Vec<String>,
        implementation: bool,
    },
}

/// What the host knows about a worker when a status is requested.
pub enum WorkerStatus {
    /// The worker is open: its live snapshot.
    Live(Box<SessionSnapshot>),
    /// The host cannot reach the worker and the journal has no attempt.
    Unknown,
    /// The worker turn stopped with an error the host could not classify.
    Failed(String),
}

/// A worker turn that can be awaited without cancelling it.
#[derive(Clone)]
pub struct TrackedTurn {
    pub id: u64,
    pub done: Shared<BoxFuture<'static, Result<bool, Arc<dyn Error + Send + Sync>>>>,
}

impl TrackedTurn {
    pub fn is_done(&self) -> bool {
        use futures_util::FutureExt;
        self.done.clone().now_or_never().is_some()
    }
}

/// Error surfaced to the model. The host keeps its typed error; the display
/// string is what the tool result carries.
#[derive(Debug)]
pub struct DelegationError(pub String);

impl Display for DelegationError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl Error for DelegationError {}

impl From<String> for DelegationError {
    fn from(value: String) -> Self {
        Self(value)
    }
}

impl From<&str> for DelegationError {
    fn from(value: &str) -> Self {
        Self(value.to_owned())
    }
}

/// MCP discovery from user and project configuration.
pub trait HostMcpConfig: Send + Sync {
    /// Loads the merged configuration and returns a connected client when any
    /// server is configured.
    fn discover(
        &self,
        home: Option<&Path>,
        root: &Path,
    ) -> Result<Option<agentor_mcp::McpClient>, String>;
}

pub use agentor_protocol::SessionPhase;
