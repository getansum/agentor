//! The team's view of one open worker session. The runtime that owns the
//! session implements [`WorkerSession`] for its handle; the team only sees the
//! operations it needs and never a runtime, a registry or a bootstrap.
//!
//! Everything durable about a worker lives on its conversation tape in the
//! environment: the runtime hands the tape over with [`WorkerSession::tape`],
//! and the team reads the worker's saved question or interrupted turn from
//! it instead of a snapshot journal.

use std::sync::Arc;

use agentor_core::{ContextReport, PermissionMode, PermissionPolicy};
use agentor_executor::{OperationSnapshot, supervisor::Supervisor};
use agentor_protocol::TaskIdentity;
use agentor_protocol::{
    CommandId, CommandResult, ImageRef, SessionCommand, SessionInstanceId, SessionPhase,
    SessionState, Transcript,
};
use agentor_tools::Workspace;
use futures_util::future::BoxFuture;
use serde::{Deserialize, Serialize};
use tokio::sync::watch;

use crate::host::DelegationSettings;
use crate::tape::SessionTape;
use agentor_session_store::SessionSubscription;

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

/// How a queued message reaches the model: guidance at the next tool boundary
/// or a follow-up after the turn completes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum InputKind {
    Steer,
    Next,
}

/// Editable input the runtime queued ahead of the worker's next turn.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PendingMessage {
    pub id: u64,
    pub kind: InputKind,
    pub text: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub images: Vec<ImageRef>,
}

/// An open worker session as the host runtime provides it.
pub trait WorkerSession: Send + Sync {
    /// The concrete host session, for runtimes that need their typed handle back.
    fn as_any(&self) -> &dyn std::any::Any;

    fn instance_id(&self) -> SessionInstanceId;
    fn phase(&self) -> SessionPhase;
    fn state(&self) -> SessionState;
    /// Follows the worker's records and state like any client of a session,
    /// without consuming its command receipt.
    fn subscribe(&self) -> Result<SessionSubscription, WorkerError>;
    /// The dialogue and tools as a client shows them now.
    fn transcript(&self) -> Result<Transcript, WorkerError>;
    /// Configured model window and the last request's usage, read together while idle.
    fn context_status(&self) -> Result<(Option<u64>, Option<ContextReport>), WorkerError>;
    fn subscribe_context(&self) -> watch::Receiver<Option<ContextReport>>;
    fn process_label(&self, id: TaskIdentity) -> Option<String>;
    fn live_tool_output(&self) -> Vec<(String, [String; 2])>;
    fn agent_name(&self) -> Option<String>;
    fn supervisor(&self) -> Supervisor;
    fn local_operations(&self) -> Vec<OperationSnapshot>;
    /// Starts or continues a turn immediately; a concurrent command is `Busy`.
    fn start(&self, input: SessionCommand) -> Result<WorkerTurn, WorkerError>;
    fn start_pending(&self, id: u64) -> Result<WorkerTurn, WorkerError>;
    /// Starts only a recorded model request; never resubmits an input or a tool.
    fn try_resume_interrupted(&self) -> Result<Option<WorkerTurn>, WorkerError> {
        Ok(None)
    }
    fn cancel_command(&self, id: CommandId);
    fn set_permission_mode(&self, mode: PermissionMode) -> Result<(), WorkerError>;
    fn permission_policy(&self) -> Result<PermissionPolicy, WorkerError>;
    /// Closes the session in its runtime; an already closed session is fine.
    fn close(&self) -> Result<(), WorkerError>;
    /// `None` when this session's tools cannot delegate to workers.
    fn delegation(&self) -> Result<Option<DelegationContext>, WorkerError>;

    /// The worker's conversation tape in the environment. `None` when the
    /// runtime keeps the session in memory: nothing about it survives a
    /// restart, and operations that need saved state are refused.
    fn tape(&self) -> Option<SessionTape> {
        None
    }

    /// Admits guidance for the running turn at its next tool boundary. The
    /// runtime records the command (`command_queued`) and its admission
    /// (`steering_admitted`) on the tape.
    fn steer(&self, _text: String, _images: Vec<ImageRef>) -> Result<(), WorkerError> {
        Err(WorkerError::Persistence(
            "steering requires a session tape".into(),
        ))
    }

    /// Input the runtime queued ahead of the next turn, in admission order,
    /// and whether the queue is paused by a cancellation or a non-terminal
    /// error.
    fn queued_input(&self) -> (bool, Vec<PendingMessage>) {
        (false, Vec::new())
    }

    /// Claims the head of the runtime's queue for a follow-up turn, once.
    fn take_queued_input(&self) -> Result<Option<PendingMessage>, WorkerError> {
        Ok(None)
    }

    /// Edits the text of a queued entry, leaving its attachments. `false`
    /// when the entry is gone.
    fn edit_queued_input(&self, _id: u64, _text: String) -> Result<bool, WorkerError> {
        Ok(false)
    }

    /// Removes just this queued entry. `false` when it is gone.
    fn remove_queued_input(&self, _id: u64) -> Result<bool, WorkerError> {
        Ok(false)
    }

    /// Pauses or resumes the runtime's editable queue: a paused queue does not
    /// turn new prompts into steering of the running turn, and holds queued
    /// follow-ups until resumed.
    fn pause_queued_input(&self, _paused: bool) -> Result<(), WorkerError> {
        Ok(())
    }
}
