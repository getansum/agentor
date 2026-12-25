//! Services the session runtime supplies to the team. The traits are narrow
//! and object-safe; `agentor-runtime` implements them, so this crate never
//! imports a session registry, a bootstrap or project data.

use std::{
    any::Any,
    future::Future,
    path::{Path, PathBuf},
    pin::Pin,
    sync::Arc,
};

use agentor_agents::{Member, Team};
use agentor_core::PermissionPolicy;
use agentor_storage::SessionId;
use agentor_tools_host::tools::AgentMailbox;

use crate::{
    agents::AgentError,
    session::{WorkerError, WorkerSession},
};

/// The bootstrap inputs of a worker session, as the host understands them.
/// They mirror the runtime's bootstrap options without naming the runtime.
#[derive(Clone)]
pub struct WorkerBootstrap<'a> {
    pub directory: &'a Path,
    pub home: Option<&'a Path>,
    pub config_path: Option<&'a Path>,
    pub profile: Option<&'a str>,
    pub policy: PermissionPolicy,
}

/// A worker session the host opens from bootstrap options.
pub struct WorkerRequest<'a> {
    pub team: Arc<Team>,
    pub member: Member,
    /// The member's mailbox, bound before the session is registered.
    pub mailbox: AgentMailbox,
    pub session_id: SessionId,
    pub bootstrap: WorkerBootstrap<'a>,
    /// Whether the member rejoins an existing team instead of being added.
    pub reopen: bool,
    /// The worker's own tape, for a worker of a saved owner. Without it the
    /// session lives in memory only.
    pub tape: Option<crate::tape::SessionTape>,
}

/// A host setup for a worker session, opaque to the team. The host that
/// prepared it is the only one that can consume it.
pub struct PreparedSetup(Box<dyn Any + Send + Sync>);

impl PreparedSetup {
    pub fn new(value: impl Any + Send + Sync) -> Self {
        Self(Box::new(value))
    }

    pub fn downcast<T: Any>(self) -> Result<T, PreparedSetup> {
        self.0.downcast().map(|boxed| *boxed).map_err(PreparedSetup)
    }
}

/// How a prepared worker session runs and where it is saved.
pub struct PreparedSession<'a> {
    pub setup: PreparedSetup,
    pub policy: PermissionPolicy,
    /// The coordinator project a coding worker's edits refer to.
    pub coding_project: Option<&'a Path>,
    /// The worker's own tape, for a worker of a saved owner. Without it the
    /// session lives in memory only.
    pub tape: Option<crate::tape::SessionTape>,
}

/// A worker session the host registers from a prepared setup.
pub struct PreparedWorker<'a> {
    pub team: Arc<Team>,
    pub member: Member,
    pub mailbox: AgentMailbox,
    pub session_id: SessionId,
    pub setup: PreparedSetup,
    pub policy: PermissionPolicy,
    /// The coordinator project a coding worker's edits refer to.
    pub coding_project: Option<&'a Path>,
    /// The worker's own tape, for a worker of a saved owner. Without it the
    /// session lives in memory only.
    pub tape: Option<crate::tape::SessionTape>,
}

/// The model and profile a worker runs with.
#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub struct WorkerSelection {
    pub profile: Option<String>,
    pub model: String,
}

/// What an automatically delegating session knows about worker configuration.
/// The runtime builds it from its bootstrap; the team only asks questions.
pub trait DelegationSettings: Send + Sync {
    /// The model and profile a new worker inherits from its coordinator.
    fn default_selection(&self) -> WorkerSelection;
    /// The selection of a named worker profile, if the configuration has it.
    fn profile(&self, name: &str) -> Option<WorkerSelection>;
    fn profiles(&self) -> Vec<String>;
    fn knows_model(&self, model: &str) -> bool;
    /// Whether implementation workers may keep project-local state (checkouts,
    /// Undo history) in this project.
    fn project_services(&self) -> bool;
    /// The home directory whose skills a worker loads.
    fn instructions_home(&self) -> Option<PathBuf>;
    /// Prepares the session setup of a coding worker in its checkout.
    fn prepare_setup(
        &self,
        directory: &Path,
        profile: Option<&str>,
        policy: PermissionPolicy,
        model: &str,
    ) -> Result<PreparedSetup, WorkerError>;
}

/// The session runtime as the team sees it.
pub trait TeamHost: Send + Sync {
    /// Runs one foreground coding turn in a detached worktree and returns its
    /// publication plan. The host owns checkout creation and the private session.
    fn run_isolated<'a>(
        &'a self,
        options: crate::work_item::IsolatedOptions<'a>,
        cancellation: &'a agentor_model::CancellationToken,
    ) -> Pin<
        Box<
            dyn Future<
                    Output = Result<
                        crate::work_item::IsolatedRun,
                        crate::work_item::IsolatedRunError,
                    >,
                > + Send
                + 'a,
        >,
    >;

    /// Opens a worker session from bootstrap options. The mailbox is bound
    /// before the session can be retrieved; the member joins or rejoins the
    /// team under the same registration.
    fn open_worker(&self, request: WorkerRequest<'_>)
    -> Result<Arc<dyn WorkerSession>, AgentError>;

    /// Registers a prepared setup as a worker session.
    fn open_prepared(
        &self,
        worker: PreparedWorker<'_>,
    ) -> Result<Arc<dyn WorkerSession>, AgentError>;

    /// The policy of a read-only research worker.
    fn read_only_policy(&self) -> PermissionPolicy;
}
