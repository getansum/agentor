//! The team's view of one open worker session. The runtime that owns the
//! session implements [`WorkerSession`] for its handle; the team only sees the
//! operations it needs and never a runtime, a registry or a bootstrap.

use std::sync::Arc;

use agentor_core::{ContextReport, PermissionMode, PermissionPolicy};
use agentor_executor::{OperationSnapshot, supervisor::Supervisor};
use agentor_journal::{PendingInput, PendingMessage};
use agentor_protocol::TaskIdentity;
use agentor_protocol::{
    CommandId, CommandResult, SessionCommand, SessionEvent, SessionInstanceId, SessionPhase,
    SessionSnapshot,
};
use agentor_tools::Workspace;
use futures_util::future::BoxFuture;
use tokio::sync::{broadcast, watch};

use crate::host::DelegationSettings;
use crate::worker_view::WorkerActivity;

/// Why a host command did not finish, in the terms the team understands. The
/// host keeps its own error type and maps it here; the messages are the ones
/// the runtime shows.
#[derive(Debug, thiserror::Error)]
pub enum WorkerError {
    #[error("turn cancelled")]
    Cancelled,
    #[error("session is closed")]
    Closed,
    #[error("session is already executing a command")]
    Busy,
    #[error("session must be reopened after a failed write or continuation")]
    ReopenRequired,
    #[error("starting a command requires an active Tokio runtime")]
    NoExecutor,
    #[error("could not persist session: {0}")]
    Persistence(String),
    #[error("skill: {0}")]
    Skill(String),
    #[error("{0}")]
    Other(String),
}

impl WorkerError {
    /// The persistence form of an arbitrary host failure.
    pub fn persistence(error: impl std::fmt::Display) -> Self {
        Self::Persistence(error.to_string())
    }
}

/// One admitted command of a worker. Dropping the receipt detaches it;
/// waiting observes the outcome without cancelling it.
pub struct WorkerTurn {
    pub id: CommandId,
    done: BoxFuture<'static, Result<CommandResult, WorkerError>>,
}

impl WorkerTurn {
    pub fn new(
        id: CommandId,
        done: BoxFuture<'static, Result<CommandResult, WorkerError>>,
    ) -> Self {
        Self { id, done }
    }

    pub async fn wait(self) -> Result<CommandResult, WorkerError> {
        self.done.await
    }
}

/// The delegation settings of a session's dispatcher with the workspace and
/// policy its tools use, for restoring a worker from a saved question.
pub struct DelegationContext {
    pub settings: Arc<dyn DelegationSettings>,
    pub workspace: Workspace,
    pub policy: PermissionPolicy,
}

/// An open worker session as the host runtime provides it.
pub trait WorkerSession: Send + Sync {
    /// The concrete host session, for runtimes that need their typed handle back.
    fn as_any(&self) -> &dyn std::any::Any;

    fn instance_id(&self) -> SessionInstanceId;
    fn phase(&self) -> SessionPhase;
    fn snapshot(&self) -> SessionSnapshot;
    fn subscribe(&self) -> broadcast::Receiver<SessionEvent>;
    /// Observe dialogue changes without consuming the worker's command receipt.
    fn watch_worker(&self) -> watch::Receiver<SessionSnapshot>;
    /// The dialogue with its live tool overlay, and the editable input queue.
    fn worker_snapshot(
        &self,
    ) -> (
        (SessionSnapshot, WorkerActivity),
        (bool, Vec<PendingMessage>),
    );
    /// Configured model window and the last request's usage, read together while idle.
    fn context_status(&self) -> Result<(Option<u64>, Option<ContextReport>), WorkerError>;
    fn subscribe_context(&self) -> watch::Receiver<Option<ContextReport>>;
    fn pending_input(&self) -> &PendingInput;
    fn process_label(&self, id: TaskIdentity) -> Option<String>;
    fn live_tool_output(&self) -> Vec<(String, [String; 2])>;
    fn agent_name(&self) -> Option<String>;
    fn supervisor(&self) -> Supervisor;
    fn local_operations(&self) -> Vec<OperationSnapshot>;
    /// Starts or continues a turn immediately; a concurrent command is `Busy`.
    fn start(&self, input: SessionCommand) -> Result<WorkerTurn, WorkerError>;
    fn start_pending(&self, id: u64) -> Result<WorkerTurn, WorkerError>;
    fn cancel_command(&self, id: CommandId);
    fn set_permission_mode(&self, mode: PermissionMode) -> Result<(), WorkerError>;
    fn permission_policy(&self) -> Result<PermissionPolicy, WorkerError>;
    /// Closes the session in its runtime; an already closed session is fine.
    fn close(&self) -> Result<(), WorkerError>;
    /// `None` when this session's tools cannot delegate to workers.
    fn delegation(&self) -> Result<Option<DelegationContext>, WorkerError>;
}
