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
use agentor_core::{GoalId, GoalRevision, PermissionPolicy};
use agentor_model::ToolDefinition;
use agentor_protocol::{
    ExternalActionKind, ExternalActionStatus, SessionOrigin, SettingChanged, SettingError,
    SettingKey, SettingPreview, SettingRequest, SettingState,
};
use agentor_tools::Workspace;
use futures_util::future::{BoxFuture, Shared};
use serde_json::Value;

use crate::tools::Supervisor;

/// The goal revision an operation of the owner conversation runs under.
pub type GoalReference = (GoalId, GoalRevision);

/// One attempt the owner conversation saved: a worker turn, a publication or
/// a reconciliation. The host owns the record; this crate only reads it.
#[derive(Debug, Clone)]
pub struct SavedAttempt {
    /// The attempt's number within its conversation, as `agent_reply` takes it.
    pub number: i64,
    /// The attempt as the model sees it in `attempt` and `unresolved`.
    pub record: Value,
    pub kind: ExternalActionKind,
    /// The worker a turn or reconciliation belongs to.
    pub worker: Option<String>,
    pub goal: Option<GoalReference>,
    pub status: ExternalActionStatus,
    /// Preview of the worker's reply.
    pub reply: Option<String>,
    /// Size of the full reply, when it is retained because the preview cuts it.
    pub reply_bytes: Option<u64>,
    /// What the coordinator should do about an attempt without a clean outcome.
    pub reconciliation_hint: &'static str,
    /// Whether the attempt still waits for an outcome, an answer or a
    /// reconciliation.
    pub unresolved: bool,
}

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
    /// Whether implementation workers may be opened: the session uses the project-local
    /// services, so it was not opened by name.
    fn project_services(&self) -> bool;
    /// Worker profiles the session loaded, if any.
    fn profiles(&self) -> Vec<String>;

    /// Starts a worker as described by the parsed `agent_start` request.
    /// `call` is the delegating tool call and `goal` the goal revision the
    /// turn runs under; both are saved with the attempt.
    fn start(
        &self,
        workspace: &Workspace,
        policy: PermissionPolicy,
        request: agentor_tools::builtin::delegation::Start,
        call: &str,
        goal: Option<GoalReference>,
    ) -> Result<(), DelegationError>;

    /// Every attempt the owner conversation saved, oldest first. `None` when
    /// the conversation is not saved: then only live workers are known.
    fn saved_attempts(&self) -> Result<Option<Vec<SavedAttempt>>, DelegationError>;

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
        goal: Option<GoalReference>,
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
        goal: Option<GoalReference>,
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
        goal: Option<GoalReference>,
    ) -> Result<Value, DelegationError>;

    /// The saved work item of a worker, for `agent_status` and `agent_cancel`.
    fn saved_worker(
        &self,
        id: &AgentInstanceId,
        workspace: &Workspace,
        policy: PermissionPolicy,
        goal: Option<GoalReference>,
    ) -> Option<Value>;

    /// The checkout to remove for `agent_cleanup`.
    fn cleanup_target(
        &self,
        id: &AgentInstanceId,
        workspace: &Workspace,
        policy: PermissionPolicy,
        goal: Option<GoalReference>,
    ) -> Result<PathBuf, DelegationError>;
    /// Removes the checkout after the operator approved it.
    fn cleanup(
        &self,
        id: &AgentInstanceId,
        workspace: &Workspace,
        policy: PermissionPolicy,
        goal: Option<GoalReference>,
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
    pub goal: Option<GoalReference>,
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
    /// The worker is open: what it is doing and its latest reply.
    Live {
        phase: SessionPhase,
        reply: Option<String>,
    },
    /// The host cannot reach the worker: only a saved attempt can describe it.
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

/// The permanent settings of the session's project. The host owns the registry
/// handlers, the model catalog and the storage; `origin` states the profile,
/// the model and the connection of the conversation that asks.
pub trait HostSettings: Send + Sync {
    fn state(&self, key: SettingKey, origin: &SessionOrigin) -> Result<SettingState, SettingError>;

    /// Checks `request` and computes what it would do. Writes nothing.
    fn preview(
        &self,
        key: SettingKey,
        request: &SettingRequest,
        origin: &SessionOrigin,
    ) -> Result<SettingPreview, SettingError>;

    /// The receipt of the change `id`, if it was saved.
    fn receipt(&self, key: SettingKey, id: &str) -> Result<Option<SettingChanged>, SettingError>;

    /// The saved changes, latest first: at most `limit` older than `before`.
    fn changes(
        &self,
        key: SettingKey,
        before: Option<u64>,
        limit: usize,
    ) -> Result<Vec<SettingChanged>, SettingError>;

    /// Saves a change the operator confirmed, as a whole or not at all.
    /// Repeating `id` returns the first receipt; a setting changed since the
    /// preview is [`SettingError::Changed`].
    fn apply(
        &self,
        preview: &SettingPreview,
        id: &str,
        proposed_by_model: bool,
        origin: &SessionOrigin,
    ) -> Result<SettingChanged, SettingError>;
}

pub use agentor_protocol::SessionPhase;
