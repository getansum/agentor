//! Application API for embedding an Agentor dialogue without a terminal.

use std::{
    collections::HashMap,
    io,
    num::NonZeroUsize,
    path::PathBuf,
    sync::{Arc, Mutex},
};

type CommitModel = Box<dyn FnOnce(&mut Session) -> Result<(), String> + Send>;

pub(crate) struct PreparedModel {
    pub session: Session,
    pub provider: Arc<dyn ModelProvider>,
    pub dispatcher: crate::tools::Dispatcher,
    pub history: Option<crate::file_history::FileHistory>,
    pub commit: CommitModel,
}

struct RunOptions<'a> {
    /// The queued command that admitted the turn: the turn is recorded
    /// under it.
    admission: Option<agentor_protocol::AttemptId>,
    handoff: Option<u64>,
    mode: Option<QueuedMode>,
    suspend: Option<&'a std::sync::atomic::AtomicBool>,
    reconfigure: &'a Arc<Mutex<Option<PreparedModel>>>,
}

pub(crate) struct PendingReconfigure {
    shared: Arc<Mutex<Option<PreparedModel>>>,
    applied: Option<PreparedModel>,
    external_actions: Option<ExternalActions>,
}

impl PendingReconfigure {
    pub fn apply(
        &mut self,
        session: &mut Session,
        _provider: &dyn ModelProvider,
    ) -> Result<Option<Arc<dyn ModelProvider>>, SessionError> {
        if self.applied.is_none() {
            let pending = self
                .shared
                .lock()
                .map_err(|_| {
                    SessionError::Output(io::Error::other("model reconfiguration lock poisoned"))
                })?
                .take();
            if let Some(pending) = pending {
                let PreparedModel {
                    session: replacement,
                    provider,
                    dispatcher,
                    history,
                    commit,
                } = pending;
                commit(session).map_err(|error| SessionError::Output(io::Error::other(error)))?;
                session.reconfigure(replacement)?;
                self.applied = Some(PreparedModel {
                    session: Session::new("reconfigured".into(), String::new(), Vec::new()),
                    provider,
                    dispatcher,
                    history,
                    commit: Box::new(|_| Ok(())),
                });
                if let Some(prepared) = self.applied.as_mut()
                    && let Some(actions) = &self.external_actions
                {
                    prepared
                        .dispatcher
                        .set_external_actions(Some(actions.clone()));
                }
            }
        }
        if let Some(prepared) = self.applied.as_ref() {
            return Ok(Some(prepared.provider.clone()));
        }
        Ok(None)
    }

    /// The origin of the configuration applied in this turn, if one was. The
    /// turn keeps its dispatcher, so the host copies the origin onto it.
    pub fn applied_origin(&self) -> Option<&agentor_protocol::SessionOrigin> {
        self.applied
            .as_ref()
            .map(|prepared| prepared.dispatcher.origin())
    }
}

use agentor_core::{CompactionClearOutcome, ContextReport, Session, SessionError, TurnOutcome};
use agentor_model::{ModelError, ModelProvider};
use tokio::{runtime::Handle, sync::watch};

pub use agentor_core::{DeletionPolicy, PermissionMode, PermissionPolicy, WorkspaceTrust};
use agentor_diagnostics::Instrument;
pub use agentor_model::CancellationToken;
use agentor_protocol::Payload as WirePayload;
use agentor_protocol::{
    ActiveTool, AnswerQuestion, CommandCancelled, CommandDispatched, CommandEdited, CommandQueued,
    CommandRemoved, QueuePayload, RecordSeq, SessionPhase, SessionState, Timeline, Transcript,
    TurnActivity,
};
pub use agentor_storage::SessionId;
use agentor_storage::{ConversationId, EnvironmentStore, Seq};
use agentor_tools::Workspace;

mod model_switch;
pub(crate) mod next_model;
mod queue;
mod recovery;
mod settings;
pub(crate) mod timeline;

#[cfg(test)]
#[path = "runtime/forced_stop_tests.rs"]
mod forced_stop_tests;
mod task_updates;
#[cfg(test)]
#[path = "runtime/timeline_tests.rs"]
mod timeline_tests;
mod usage;
mod wakeup;
pub use agentor_protocol::{CommandId, CommandResult, SessionCommand, SessionInstanceId};
pub use agentor_session_store::SessionSubscription;
use queue::Queue;
pub use queue::RunningTurn;
use wakeup::TurnCommand;

use crate::tools::Editing;
use crate::{
    BootstrapOptions, SetupError,
    agents::AgentMailbox,
    background::{PromptTaskHandle, WorkflowTaskHandle},
    bootstrap,
    compaction::{self, CompactionTaskHandle},
    execution::{
        Activity, ContinueError, Execution, SaveError, SessionLog, check_cancellation, completed,
        finish_turn,
    },
    file_history::FileHistory,
    goal::{self, GoalSnapshot, GoalTransition, GoalUpdateError},
    session_store::{
        ExternalActionKind, ExternalActionStatus, ExternalActions, QuestionCheckpoint,
    },
    tasks::{CancelOutcome, TaskKey, TaskOwner, TaskService, TaskSummary, TaskType},
    tools::{self, Dispatcher, ToolHostError},
};
use timeline::TurnTimeline;

/// An in-process application. Each opened session has one writer; independent
/// sessions can run concurrently. Dropping an event receiver does not stop work.
///
/// One runtime owns one environment connection (the Agentor Environment
/// store): the foreground session, its workers and delegation share it, so the
/// tape of a conversation is written by every view and read from one place.
#[derive(Clone)]
pub struct Runtime {
    pub(crate) coordination: Arc<agentor_team::TeamState>,
    pub(crate) team_host: crate::team_host::RuntimeTeamHost,
    sessions: Arc<Mutex<Registry>>,
    permissions: crate::permissions::PermissionRequests,
    /// Shared environment connection: the single store of tapes for this
    /// runtime and every session it opens.
    environment: Arc<std::sync::OnceLock<SharedEnvironment>>,
    /// The kind of client that embeds this runtime, stated once at launch and
    /// shared by every scope and session of the application.
    client: Arc<std::sync::OnceLock<agentor_protocol::ClientKind>>,
}

impl Default for Runtime {
    /// An application with an empty registry whose workers are served by its
    /// own team host.
    fn default() -> Self {
        let host = crate::team_host::RuntimeTeamHost::default();
        let coordination = Arc::new(agentor_team::TeamState::new(Arc::new(host.clone())));
        let environment = Arc::new(std::sync::OnceLock::new());
        host.bind(&coordination, Arc::clone(&environment));
        Self {
            coordination,
            team_host: host,
            sessions: Arc::default(),
            permissions: crate::permissions::PermissionRequests::default(),
            environment,
            client: Arc::default(),
        }
    }
}

pub(crate) use agentor_session_store::SharedEnvironment;

type Registry = HashMap<(PathBuf, SessionId), RegisteredSession>;

impl Runtime {
    /// A view of this runtime's team, without attempts or an owner session.
    pub fn coordination(&self) -> agentor_team::Coordination {
        self.coordination.coordination()
    }

    /// The conversation catalog of the shared environment (newer first).
    pub fn conversations(
        &self,
        filter: agentor_storage::ConversationFilter<'_>,
    ) -> Result<Vec<agentor_storage::ConversationRecord>, RuntimeError> {
        let Some(environment) = self.environment() else {
            return Ok(Vec::new());
        };
        let store = environment.lock().map_err(|_| RuntimeError::Closed)?;
        store
            .conversations(filter)
            .map_err(|error| RuntimeError::Persistence(error.to_string()))
    }

    /// The tape of the session `id` of the working root `root` in the shared
    /// environment, created on first use: the root is registered in the
    /// environment catalog and the session's conversation gets its Git area,
    /// so the team can tell which working root owns its project data. `None`
    /// when this runtime has no environment bound.
    pub fn owner_tape(
        &self,
        id: &SessionId,
        root: &crate::WorkspaceRoot,
    ) -> Result<Option<agentor_team::SessionTape>, RuntimeError> {
        self.environment()
            .map(|environment| TapeSource::Shared(environment).tape(id, root))
            .transpose()
            .map_err(|error| RuntimeError::Persistence(error.to_string()))
    }
}

/// Delegation must survive replacing a view handle, but must not retain the
/// registry containing its own dispatcher.
pub(crate) struct WeakRuntime {
    sessions: std::sync::Weak<Mutex<Registry>>,
    coordination: std::sync::Weak<agentor_team::TeamState>,
    team_host: crate::team_host::RuntimeTeamHost,
    permissions: crate::permissions::PermissionRequests,
    environment: Arc<std::sync::OnceLock<SharedEnvironment>>,
    client: Arc<std::sync::OnceLock<agentor_protocol::ClientKind>>,
}

impl WeakRuntime {
    pub(crate) fn upgrade(&self) -> Option<Runtime> {
        Some(Runtime {
            sessions: self.sessions.upgrade()?,
            coordination: self.coordination.upgrade()?,
            team_host: self.team_host.clone(),
            permissions: self.permissions.clone(),
            environment: Arc::clone(&self.environment),
            client: Arc::clone(&self.client),
        })
    }
}

fn host_error(error: RuntimeError) -> agentor_team::CoordinationError {
    agentor_team::CoordinationError::Host(Box::new(error))
}

impl RuntimeError {
    /// An explicit pause leaves the assignment open. It is not a successful completion.
    pub fn is_assignment_paused(&self) -> bool {
        matches!(
            self,
            Self::Session(SessionError::IncompleteAssignment(
                crate::execution::REPORTED_BLOCKER
            ))
        )
    }
}

#[derive(Debug, thiserror::Error)]
pub enum RuntimeError {
    #[error(transparent)]
    McpOperation(#[from] agentor_mcp::McpError),
    #[error("MCP requires configured servers, workspace trust and a writable session")]
    McpUnavailable,
    #[error(transparent)]
    Mcp(#[from] crate::mcp_check::McpCheckError),
    #[error(transparent)]
    Setup(#[from] SetupError),
    #[error(transparent)]
    Permission(#[from] crate::permissions::PermissionError),
    #[error("session is already open in this runtime")]
    AlreadyOpen,
    #[error("session is already executing a command")]
    Busy,
    /// Nothing ran: the command can be repeated once the other client is done.
    #[error("the session is in use by another client")]
    SessionInUse,
    #[error("Workspace explicitly marked untrusted. Review the stored decision and restart.")]
    UntrustedWorkspace,
    #[error("session is waiting for an answer")]
    WaitingForAnswer,
    /// The message was not sent: neither to the chosen model nor silently to
    /// another one. The choice is closed; repeating the message uses the
    /// conversation's model.
    #[error(
        "the one-time model choice was not applied: {0}; send the message again to use the current model"
    )]
    NextModel(String),
    #[error("session has no recorded answer")]
    NoRecordedAnswer,
    #[error("session must be reopened after a failed write or continuation")]
    ReopenRequired,
    #[error("session is closed")]
    Closed,
    #[error("starting a command requires an active Tokio runtime")]
    NoExecutor,
    #[error("invalid answer: {0}")]
    InvalidAnswer(#[from] agentor_protocol::InvalidAnswer),
    #[error(transparent)]
    Session(#[from] SessionError),
    #[error("transparent")]
    ToolHost(#[from] crate::tools::ToolHostError),
    #[error(transparent)]
    PermissionMode(#[from] tools::SetPermissionModeError),
    #[error(transparent)]
    Goal(#[from] GoalUpdateError),
    #[error(transparent)]
    BackgroundPrompt(#[from] crate::background::PromptError),
    #[error(transparent)]
    Compaction(#[from] crate::compaction::CompactionStartError),
    #[error(transparent)]
    GenerateCompaction(#[from] crate::compaction::GenerateCompactionError),
    #[error(transparent)]
    InstallCompaction(#[from] crate::compaction::CompactionInstallError),
    #[error("could not persist session: {0}")]
    Persistence(String),
    #[error("skill: {0}")]
    Skill(String),
    #[error("turn cancelled")]
    Cancelled,
    #[error("runtime worker stopped: {0}")]
    Worker(#[from] tokio::task::JoinError),
}

impl From<SaveError> for RuntimeError {
    fn from(error: SaveError) -> Self {
        match error {
            SaveError::Busy => Self::SessionInUse,
            error => Self::Persistence(error.to_string()),
        }
    }
}

/// A dispatcher bound to this runtime's host services: the `session_goal`
/// tool and MCP discovery. Every session dispatcher in the runtime is built
/// here, so no session loses the goal tool. The caller installs the catalog
/// on its session (`register_prepared`, `run_once`). `origin` states the
/// client, the profile and the model the session was prepared with.
pub(crate) fn session_dispatcher(
    workspace: &Workspace,
    policy: PermissionPolicy,
    editing: Editing,
    web_search: crate::tools::WebSearch,
    origin: agentor_protocol::SessionOrigin,
) -> Dispatcher {
    use crate::tools_host::{GoalToolHost, McpConfigHost};
    Dispatcher::new(workspace, policy)
        .with_editing(editing)
        .with_web_search(web_search)
        .with_origin(origin)
        .with_goal_tool(Arc::new(GoalToolHost))
        .with_mcp_config(Arc::new(McpConfigHost))
}

/// Session configuration. The session lives on its tape in `environment`, or
/// in the environment bound to the runtime; without either it stays in memory.
pub struct SessionOptions<'a> {
    pub bootstrap: BootstrapOptions<'a>,
    pub id: SessionId,
    pub history: Option<FileHistory>,
    /// Лента сессии: своя среда или разделяемое хранилище (воркер команды).
    pub environment: Option<TapeSource>,
}

/// Где живёт лента сессии.
#[derive(Clone)]
pub enum TapeSource {
    /// Среда по пути (владелец сессии; создание — явное).
    Root(agentor_storage::EnvironmentRoot),
    /// Уже открытая среда: сессия получает в ней диалог своего рабочего
    /// корня, как в среде по пути.
    Shared(SharedEnvironment),
    /// Существующий диалог в разделяемом хранилище уже открытой среды
    /// (лента воркера, созданная командой рядом с лентой владельца).
    Conversation(SharedEnvironment, ConversationId),
}

impl TapeSource {
    /// The tape of the session `id` working in `root`. An environment given
    /// by its location is opened, or initialized on first use, and the
    /// session's conversation is bound to `root` there.
    pub fn tape(
        self,
        id: &SessionId,
        root: &crate::WorkspaceRoot,
    ) -> Result<agentor_session_store::SessionTape, Box<dyn std::error::Error>> {
        let store = match self {
            Self::Conversation(store, conversation) => {
                return Ok(agentor_session_store::SessionTape::new(store, conversation));
            }
            Self::Shared(store) => store,
            Self::Root(environment) => {
                SharedEnvironment::new(environment.open().or_else(|_| environment.initialize())?)
            }
        };
        Ok(agentor_session_store::SessionTape::in_workspace(
            store,
            id,
            root,
            crate::project_data::git_context(root)?,
        )?)
    }
}

impl Runtime {
    pub(crate) fn downgrade(&self) -> WeakRuntime {
        WeakRuntime {
            sessions: Arc::downgrade(&self.sessions),
            coordination: self.coordination.weak(),
            team_host: self.team_host.clone(),
            permissions: self.permissions.clone(),
            environment: Arc::clone(&self.environment),
            client: Arc::clone(&self.client),
        }
    }

    /// States which kind of client embeds this runtime. The first statement
    /// wins; returns whether this call made it. Sessions opened before it see
    /// an unknown client, so a client identifies itself before opening any.
    pub fn identify_client(&self, client: agentor_protocol::ClientKind) -> bool {
        self.client.set(client).is_ok()
    }

    /// The identified client, or [`agentor_protocol::ClientKind::Unknown`].
    pub fn client(&self) -> agentor_protocol::ClientKind {
        self.client.get().copied().unwrap_or_default()
    }

    /// Completes a bootstrap's origin with the client this runtime serves.
    pub(crate) fn origin(
        &self,
        origin: agentor_protocol::SessionOrigin,
    ) -> agentor_protocol::SessionOrigin {
        agentor_protocol::SessionOrigin {
            client: self.client(),
            ..origin
        }
    }

    /// The shared environment connection of this runtime, if one is bound.
    pub fn environment(&self) -> Option<SharedEnvironment> {
        self.environment.get().cloned()
    }

    /// Binds an already opened environment when this runtime has none.
    pub fn bind_environment(&self, store: EnvironmentStore) -> bool {
        self.environment.set(SharedEnvironment::new(store)).is_ok()
    }

    /// Shares another runtime's environment slot by handle, so binding an
    /// environment later in the owner also becomes visible here.
    pub(crate) fn bind_shared_environment_slot(
        &mut self,
        slot: Arc<std::sync::OnceLock<SharedEnvironment>>,
    ) {
        self.environment = slot;
    }

    /// Opens and binds the environment at `root` when this runtime has none.
    /// An existing environment is opened; a missing one is initialized only
    /// when `create` is set. Returns whether an environment is bound.
    pub fn ensure_environment(
        &self,
        root: &agentor_storage::EnvironmentRoot,
        create: bool,
    ) -> bool {
        if self.environment().is_some() {
            return true;
        }
        let opened = root.open().or_else(|_| {
            if create {
                root.initialize()
            } else {
                root.open()
            }
        });
        match opened {
            Ok(store) => self.bind_environment(store),
            Err(error) => {
                agentor_diagnostics::warn!(event = "environment_unavailable", %error);
                false
            }
        }
    }

    /// The shared environment connection of the runtime's registry: every
    /// session, worker and the team use this one connection.
    pub fn shared_environment(&self) -> Option<SharedEnvironment> {
        self.environment()
    }

    /// A fresh foreground registry permits preparing a replacement for the same
    /// session ID without disturbing the workspace team or permission queue.
    pub(crate) fn foreground_scope(&self) -> Self {
        Self {
            coordination: self.coordination.clone(),
            team_host: self.team_host.clone(),
            permissions: self.permissions.clone(),
            sessions: Arc::default(),
            environment: Arc::clone(&self.environment),
            client: Arc::clone(&self.client),
        }
    }

    pub(crate) fn conversation_scope(&self) -> Self {
        Self {
            permissions: self.permissions.clone(),
            environment: Arc::clone(&self.environment),
            client: Arc::clone(&self.client),
            ..Self::default()
        }
    }

    /// Pending permission decisions across this runtime's workspaces.
    pub fn permissions(&self) -> &crate::permissions::PermissionRequests {
        &self.permissions
    }

    /// Prepares or restores a session without contacting the model.
    pub fn open_session(&self, options: SessionOptions<'_>) -> Result<SessionHandle, RuntimeError> {
        self.open_session_registered(options, None, || Ok(()))
    }

    /// Binds the session's mailbox before restoring a checkpoint. Registration
    /// must succeed before any caller can retrieve or start the session.
    pub(crate) fn open_session_with_mailbox(
        &self,
        options: SessionOptions<'_>,
        mailbox: AgentMailbox,
        register: impl FnOnce() -> Result<(), agentor_agents::TeamError>,
    ) -> Result<SessionHandle, RuntimeError> {
        self.open_session_registered(options, Some(mailbox), || {
            register().map_err(|error| RuntimeError::Persistence(error.to_string()))
        })
    }

    fn open_session_registered<E: From<RuntimeError>>(
        &self,
        options: SessionOptions<'_>,
        mailbox: Option<AgentMailbox>,
        register: impl FnOnce() -> Result<(), E>,
    ) -> Result<SessionHandle, E> {
        let policy = options.bootstrap.policy;
        let setup = bootstrap(options.bootstrap).map_err(RuntimeError::from)?;
        let dispatcher = session_dispatcher(
            &setup.workspace,
            policy,
            setup.editing,
            setup.web_search.clone(),
            self.origin(setup.origin.clone()),
        );
        // The tape comes from the runtime's shared environment unless the
        // caller names another one (a fixture, a worker's conversation).
        let tape = options
            .environment
            .map(|source| source.tape(&options.id, &setup.root))
            .transpose()
            .map_err(|error| RuntimeError::Persistence(error.to_string()))?;
        self.register_prepared(
            setup,
            dispatcher,
            options.id,
            (options.history, tape),
            mailbox,
            register,
        )
    }

    pub(crate) fn register_prepared<E: From<RuntimeError>>(
        &self,
        mut setup: crate::Setup,
        mut dispatcher: Dispatcher,
        id: SessionId,
        (history, tape): (Option<FileHistory>, Option<agentor_team::SessionTape>),
        mailbox: Option<AgentMailbox>,
        register: impl FnOnce() -> Result<(), E>,
    ) -> Result<SessionHandle, E> {
        dispatcher.set_skill_home(setup.skill_home);
        let key = (setup.root.as_path().to_path_buf(), id);
        let mut sessions = self.sessions.lock().map_err(|_| RuntimeError::Closed)?;
        if sessions.contains_key(&key) {
            return Err(RuntimeError::AlreadyOpen.into());
        }
        // The session's tape: a ready one (a team worker's) comes from the
        // caller; otherwise the session gets its conversation in the
        // runtime's shared environment.
        let tape = match tape {
            Some(tape) => Some(tape),
            None => self.owner_tape(&key.1, &setup.root)?,
        };
        let agent_id = mailbox
            .as_ref()
            .map(|mailbox| mailbox.instance_id().0.clone());
        if let Some(mailbox) = mailbox {
            dispatcher = dispatcher.local_only();
            SessionHandle::attach_mailbox(&mut setup.session, &mut dispatcher, mailbox)?;
        } else {
            // The catalog carries the host tools, so it comes from the dispatcher
            // rather than from a bare `configure_catalog`.
            dispatcher
                .install_catalog(&mut setup.session)
                .map_err(RuntimeError::from)?;
        }
        let handle = SessionHandle::restore(
            Arc::new(self.clone()),
            setup.session,
            setup.provider,
            setup.workspace,
            dispatcher,
            history,
            tape,
        )?;
        register()?;
        Self::bind(&mut sessions, key, &handle, agent_id);
        Ok(handle)
    }

    /// Register a freshly built, exclusively owned session before exposing it to clients.
    pub(crate) fn register_configured(
        &self,
        root: PathBuf,
        id: SessionId,
        handle: SessionHandle,
        agent_id: Option<String>,
    ) -> Result<SessionHandle, RuntimeError> {
        let mut sessions = self.sessions.lock().map_err(|_| RuntimeError::Closed)?;
        let key = (root, id);
        if sessions.contains_key(&key) || Arc::strong_count(&handle.inner.state) != 1 {
            return Err(RuntimeError::AlreadyOpen);
        }
        debug_assert!(Arc::ptr_eq(&self.sessions, &handle.runtime.sessions));
        Self::bind(&mut sessions, key, &handle, agent_id);
        Ok(handle)
    }

    fn bind(
        sessions: &mut Registry,
        key: (PathBuf, SessionId),
        handle: &SessionHandle,
        agent_id: Option<String>,
    ) {
        handle.inner.span.record("session_id", key.1.as_str());
        handle.inner.view.update(|state| {
            state.session_id = Some(key.1.as_str().to_owned());
            state.agent_id = agent_id;
        });
        sessions.insert(key, handle.inner.clone());
    }

    /// Retrieves the handle for an open session by its canonical workspace path.
    pub fn session(&self, workspace: &std::path::Path, id: &SessionId) -> Option<SessionHandle> {
        self.sessions
            .lock()
            .ok()?
            .get(&(workspace.to_path_buf(), id.clone()))
            .cloned()
            .map(|inner| SessionHandle {
                inner,
                runtime: Arc::new(self.clone()),
            })
    }

    /// Closes a session that is not running, invalidating all its handles.
    pub fn close_session(&self, handle: &SessionHandle) -> Result<(), RuntimeError> {
        self.close_after(handle, false, || Ok(()))
    }

    /// Commit catalog changes with new turns and tasks excluded. A failed
    /// write leaves all handles valid and the old session registered.
    pub(crate) fn close_after<E: From<RuntimeError>>(
        &self,
        handle: &SessionHandle,
        preserve_work: bool,
        commit: impl FnOnce() -> Result<(), E>,
    ) -> Result<(), E> {
        let mut sessions = self.sessions.lock().map_err(|_| RuntimeError::Closed)?;
        let Some(key) = sessions.iter().find_map(|(key, opened)| {
            Arc::ptr_eq(&opened.state, &handle.inner.state).then(|| key.clone())
        }) else {
            return Err(RuntimeError::Closed.into());
        };
        let mut state = handle
            .inner
            .state
            .try_lock()
            .map_err(|_| RuntimeError::Busy)?;
        let mut tasks = handle
            .inner
            .tasks
            .lock()
            .map_err(|_| RuntimeError::Closed)?;
        if preserve_work
            && tasks
                .as_ref()
                .is_some_and(|service| service.list().iter().any(|task| task.finished_at.is_none()))
        {
            return Err(RuntimeError::Busy.into());
        }
        let mut mode = handle.inner.mode.lock().map_err(|_| RuntimeError::Closed)?;
        commit()?;
        *mode = None;
        *state = None;
        *tasks = None;
        sessions.remove(&key);
        Ok(())
    }
}

#[derive(Clone)]
pub struct SessionHandle {
    runtime: Arc<Runtime>,
    inner: RegisteredSession,
}

// The runtime registry owns sessions but never a reference back to the runtime.
#[derive(Clone)]
struct RegisteredSession {
    local_only: bool,
    /// The end of the tape when the session was opened.
    opened_at: Seq,
    workflow: Arc<Mutex<crate::workflow::ManualWorkflowRuns>>,
    state: Arc<tokio::sync::Mutex<Option<LiveSession>>>,
    mode: LiveMode,
    queue: Queue,
    view: View,
    tasks: Arc<Mutex<Option<TaskService>>>,
    task_attempts: Option<ExternalActions>,
    reconfigure: Arc<Mutex<Option<PreparedModel>>>,
    /// The model proposals of this instance: the dispatcher serves the
    /// model's side, the client decides here without waiting for a turn.
    next_model: Arc<agentor_tools_host::next_model::NextModel>,
    /// The project's settings, shared with the dispatcher in the same way.
    settings: Arc<agentor_tools_host::settings::Settings>,
    span: agentor_diagnostics::Span,
    /// Лента среды для состояний очереди и задач: общая для всех команд,
    /// не зависит от блокировки сессии.
    timeline: TurnTimeline,
}

/// An explicit process bound to the session's current permission policy.
pub struct SessionLocalCommand {
    command: crate::permissions::PreparedLocalCommand,
    action_kind: crate::process::ExternalActionKind,
    external_actions: Option<crate::session_store::ExternalActions>,
    _guard: tokio::sync::OwnedMutexGuard<Option<LiveSession>>,
}

impl SessionLocalCommand {
    pub fn request_id(&self) -> Option<agentor_protocol::PermissionRequestId> {
        self.command.request_id()
    }

    pub async fn run(
        self,
        cancellation: CancellationToken,
    ) -> Result<crate::process::ExecOutcome, crate::permissions::PermissionError> {
        crate::process::run_prepared(
            self.command,
            self.external_actions.as_ref(),
            self.action_kind,
            cancellation,
        )
        .await
    }
}

impl SessionHandle {
    /// List skills eligible for explicit user invocation.
    pub fn skills(&self) -> Result<serde_json::Value, RuntimeError> {
        let state = self
            .inner
            .state
            .try_lock()
            .map_err(|_| RuntimeError::Busy)?;
        Ok(state
            .as_ref()
            .ok_or(RuntimeError::Closed)?
            .dispatcher
            .user_skills())
    }

    /// Editable user input is independent of the lock held by a running turn.
    pub fn pending_input(&self) -> &crate::PendingInput {
        &self.inner.view.input
    }

    /// Coordinates agents with this session as the owner of their operation records.
    pub fn coordination(&self) -> agentor_team::Coordination {
        let tape = self.owner_tape();
        self.runtime()
            .coordination()
            .with_tape(tape)
            .with_owner(Arc::new(crate::team_host::Worker(self.clone())))
    }

    /// The delegation settings of this session's dispatcher with the workspace
    /// and policy its tools use, or `None` when it cannot delegate.
    pub(crate) fn delegation_context(
        &self,
    ) -> Result<Option<agentor_team::DelegationContext>, RuntimeError> {
        let state = self
            .inner
            .state
            .try_lock()
            .map_err(|_| RuntimeError::Busy)?;
        let state = state.as_ref().ok_or(RuntimeError::Closed)?;
        Ok(state.dispatcher.delegation().and_then(|delegation| {
            agentor_team::coordination::host::model_delegation(delegation.host.as_ref())
                .and_then(|delegation| delegation.settings())
                .map(|settings| agentor_team::DelegationContext {
                    settings,
                    workspace: state.workspace.clone(),
                    policy: state.dispatcher.policy(),
                })
        }))
    }

    /// What the conversation left unsettled before it was opened here, as it
    /// stands now. A session that is not saved leaves nothing.
    pub fn recovery(&self) -> Result<crate::session_store::Recovery, RuntimeError> {
        self.inner
            .task_attempts
            .as_ref()
            .map(|attempts| attempts.recovery(self.inner.opened_at))
            .transpose()
            .map(Option::unwrap_or_default)
            .map_err(|error| RuntimeError::Persistence(error.to_string()))
    }

    /// Whether the session has accepted a command since it was opened. Once it
    /// has, the interrupted turns recorded at open describe work the operator has
    /// already moved past, and clients stop warning about them.
    pub fn turn_started_after_open(&self) -> bool {
        self.inner
            .state
            .try_lock()
            .ok()
            .and_then(|state| state.as_ref().map(|state| !state.restored))
            .unwrap_or(true)
    }

    /// Shares the original registry and permission requests with background agents.
    pub fn runtime(&self) -> Arc<Runtime> {
        Arc::clone(&self.runtime)
    }

    /// Test fixture with an injected provider, outside the application registry.
    /// Without a tape the session stays in memory.
    #[cfg(any(test, feature = "test-support"))]
    pub fn from_parts(
        mut session: Session,
        provider: Arc<dyn ModelProvider>,
        workspace: Workspace,
        policy: PermissionPolicy,
        editing: Editing,
        tape: Option<agentor_session_store::SessionTape>,
        history: Option<FileHistory>,
    ) -> Result<Self, RuntimeError> {
        let dispatcher = session_dispatcher(
            &workspace,
            policy,
            editing,
            Default::default(),
            Default::default(),
        );
        dispatcher.install_catalog(&mut session)?;
        Self::restore(
            Arc::new(Runtime::default()),
            session,
            provider,
            workspace,
            dispatcher,
            history,
            tape,
        )
    }

    /// Sets up both sides of model coordination before restoring the session.
    pub(crate) fn attach_mailbox(
        session: &mut Session,
        dispatcher: &mut Dispatcher,
        mailbox: AgentMailbox,
    ) -> Result<(), RuntimeError> {
        Ok(dispatcher.attach_mailbox(session, mailbox)?)
    }

    pub(crate) fn restore(
        runtime: Arc<Runtime>,
        mut session: Session,
        provider: Arc<dyn ModelProvider>,
        workspace: Workspace,
        mut dispatcher: Dispatcher,
        history: Option<FileHistory>,
        tape: Option<agentor_session_store::SessionTape>,
    ) -> Result<Self, RuntimeError> {
        if history.is_some() {
            dispatcher.enable_history(&mut session)?;
        }
        let tape = tape
            .map_or_else(agentor_session_store::SessionTape::in_memory, Ok)
            .map_err(persistence)?;
        let opened_at = tape.head().map_err(persistence)?;
        let timeline = TurnTimeline::of(tape.clone());
        let workflow =
            crate::workflow::ManualWorkflowRuns::of(tape.clone()).map_err(persistence)?;
        let workflow = Arc::new(Mutex::new(workflow));
        let (log, pending) = SessionLog::restore(tape, &mut session)
            .map_err(|error| RuntimeError::Persistence(error.to_string()))?;
        let phase = match &pending {
            Some(checkpoint) if checkpoint.answer.is_some() => {
                SessionPhase::AnswerRecorded(checkpoint.question.clone())
            }
            Some(checkpoint) => SessionPhase::WaitingForAnswer(checkpoint.question.clone()),
            None => SessionPhase::Idle,
        };
        static NEXT_INSTANCE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        let view = View::new(
            SessionState {
                instance_id: SessionInstanceId(
                    NEXT_INSTANCE.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
                ),
                session_id: None,
                agent_id: None,
                opened_at: agentor_protocol::RecordSeq(opened_at.0),
                tasks: Vec::new(),
                active_command: None,
                queued_commands: Vec::new(),
                revision: 0,
                phase,
                active_tool: None,
                activity: None,
            },
            session.goal().map(agentor_core::Goal::snapshot),
            timeline.clone(),
        );
        let mut tasks = TaskService::new(
            workspace.root(),
            Arc::clone(&provider),
            session.model(),
            TaskOwner::Runtime,
        );
        let registry = dispatcher.process_registry();
        dispatcher.supervisor = view.supervisor.clone();
        let process_key = tasks.bind_processes(registry.clone());
        let process_view = view.clone();
        dispatcher.on_process(move |handle, _label| {
            let key = process_key(handle.id());
            process_view.monitor_task((key, handle), None);
        });
        let coordinator = dispatcher.delegation().map(|_| runtime.downgrade());
        let supervisor = view.supervisor.clone();
        session.set_live_notes_source(move || {
            let mut notes = task_updates::process_context(&registry);
            notes.extend(supervisor.context());
            if let Some(runtime) = coordinator.as_ref().and_then(WeakRuntime::upgrade)
                && let Ok(agents) = runtime.coordination().list()
            {
                for agent in agents {
                    let phase = match agent.phase {
                        SessionPhase::Idle => "idle; collect result with agent_status",
                        SessionPhase::Running | SessionPhase::AnswerRecorded(_) => "working",
                        SessionPhase::WaitingForAnswer(_) => "needs input",
                        SessionPhase::Failed => "failed",
                    };
                    notes.push(format!("Agent {:?}: {phase}", agent.member.instance_id.0));
                }
            }
            notes
        });
        dispatcher.resume_memory(log.capture_outbox(), &CancellationToken::new());
        // Область операций команды — лента владельца. Без ленты область не
        // создаётся: восстановление воркеров требует записи в ленту.
        let scope = log
            .is_persistent()
            .then(|| agentor_team::ExternalActions::new(timeline.tape().clone()));
        if !dispatcher.is_local_only()
            && let Some(scope) = &scope
        {
            let coordination = runtime.coordination();
            coordination.reconcile_workers(scope, dispatcher.policy());
            coordination.collect_worker_checkouts(scope, dispatcher.policy());
        }
        let task_attempts = log.external_actions(&session, None, None);
        let span = agentor_diagnostics::info_span!("runtime_session", workspace = %workspace.root().display(), session_id = agentor_diagnostics::field::Empty);
        let local_only = dispatcher.is_local_only();
        let next_model = dispatcher.next_model().clone();
        let settings = dispatcher.settings().clone();
        dispatcher.attach_permissions(runtime.permissions.clone());
        let provider: Arc<dyn ModelProvider> = Arc::new(usage::Metered {
            supervisor: view.supervisor.clone(),
            inner: provider,
            totals: runtime.coordination.usage(),
        });
        dispatcher.sampling = Some((provider.clone(), session.model().to_owned()));
        let tasks = Arc::new(Mutex::new(Some(tasks)));
        let mode = Arc::new(Mutex::new(Some(dispatcher.policy().mode())));
        let state = LiveSession {
            mode: mode.clone(),
            tasks: tasks.clone(),
            session,
            provider: provider.clone(),
            workspace,
            log,
            resume: None,
            pending,
            execution: Execution::default(),
            dispatcher,
            restored: true,
            failed: false,
            history,
            active_reconfigure: None,
            prepare_once: None,
            displaced: None,
        };
        Ok(Self {
            runtime,
            inner: RegisteredSession {
                local_only,
                opened_at,
                workflow,
                state: Arc::new(tokio::sync::Mutex::new(Some(state))),
                mode,
                queue: Queue::default(),
                view,
                tasks,
                task_attempts,
                reconfigure: Arc::default(),
                next_model,
                settings,
                span,
                timeline,
            },
        })
    }

    pub(crate) fn prepared_model(&self) -> Result<PreparedModel, RuntimeError> {
        let mut guard = self
            .inner
            .state
            .try_lock()
            .map_err(|_| RuntimeError::Busy)?;
        let state = guard.as_mut().ok_or(RuntimeError::Closed)?;
        let session = std::mem::replace(
            &mut state.session,
            Session::new("preparing".into(), String::new(), Vec::new()),
        );
        let policy = state.dispatcher.policy();
        let provider = state.provider.clone();
        let dispatcher = std::mem::replace(
            &mut state.dispatcher,
            // A placeholder until the prepared model takes over; it never dispatches.
            Dispatcher::new(&state.workspace, policy),
        );
        Ok(PreparedModel {
            session,
            provider,
            dispatcher,
            history: state.history.take(),
            commit: Box::new(|_| Ok(())),
        })
    }

    pub(crate) fn queue_model(&self, prepared: PreparedModel) -> Result<(), RuntimeError> {
        let mut pending = self
            .inner
            .reconfigure
            .lock()
            .map_err(|_| RuntimeError::Closed)?;
        if pending.is_some() {
            return Err(RuntimeError::Busy);
        }
        *pending = Some(prepared);
        self.inner
            .next_model
            .invalidate(agentor_protocol::StaleReason::ModelChanged);
        self.inner
            .settings
            .invalidate(agentor_protocol::StaleReason::ModelChanged);
        Ok(())
    }

    /// The session owns the manual run across view changes. Only hold this
    /// short-lived guard while applying a synchronous workflow operation.
    pub(crate) fn workflow(
        &self,
    ) -> Result<std::sync::MutexGuard<'_, crate::workflow::ManualWorkflowRuns>, RuntimeError> {
        self.inner.workflow.try_lock().map_err(|error| match error {
            std::sync::TryLockError::WouldBlock => RuntimeError::Busy,
            std::sync::TryLockError::Poisoned(_) => RuntimeError::Closed,
        })
    }

    /// What the session is doing now. Its dialogue and results are in
    /// [`Self::transcript`]; a client that shows both follows [`Self::subscribe`].
    pub fn state(&self) -> SessionState {
        self.inner.view.snapshot.borrow().clone()
    }

    /// The session's timeline from its beginning, then every record and state
    /// change after it. A subscriber that falls behind loses nothing, and
    /// dropping it stops no work.
    pub fn subscribe(&self) -> Result<SessionSubscription, RuntimeError> {
        SessionSubscription::new(
            self.inner.timeline.tape().clone(),
            Seq(0),
            self.inner.view.snapshot.subscribe(),
        )
        .map_err(persistence)
    }

    /// [`Self::subscribe`] without the past: its timeline holds the state and no
    /// records. For a client that shows only what happens from now on.
    pub fn follow(&self) -> Result<SessionSubscription, RuntimeError> {
        let tape = self.inner.timeline.tape();
        SessionSubscription::new(
            tape.clone(),
            tape.head().map_err(persistence)?,
            self.inner.view.snapshot.subscribe(),
        )
        .map_err(persistence)
    }

    /// The records after `after` with the current state, also during a turn.
    pub fn timeline(&self, after: RecordSeq) -> Result<Timeline, RuntimeError> {
        // The state is read first: the records it follows are on the tape.
        let state = self.state();
        let records = self
            .inner
            .timeline
            .tape()
            .records(Seq(after.0))
            .map_err(persistence)?;
        Ok(Timeline {
            head: records.last().map_or(after, |record| record.session.seq),
            records,
            state,
        })
    }

    /// Up to `limit` records before `before`, in tape order.
    pub fn timeline_before(
        &self,
        before: RecordSeq,
        limit: u32,
    ) -> Result<Vec<agentor_protocol::Record>, RuntimeError> {
        self.inner
            .timeline
            .tape()
            .records_before(Seq(before.0), limit)
            .map_err(persistence)
    }

    /// What a client shows of the conversation now, also during a turn.
    pub fn transcript(&self) -> Result<Transcript, RuntimeError> {
        let Timeline { records, state, .. } = self.timeline(RecordSeq(0))?;
        Ok(Transcript::opened(&records, state.opened_at))
    }

    /// Live tools, model calls and worker dependencies, even when a turn holds
    /// the session writer. Quiet is advisory; it does not imply failure.
    pub fn operations(&self) -> Vec<crate::OperationSnapshot> {
        let mut operations = self.local_operations();
        if !self.inner.local_only {
            for worker in crate::team_host::worker_handles(&self.coordination()) {
                operations.extend(worker.local_operations());
            }
        }
        operations
    }

    /// Bounded output from active shell calls in this session.
    pub fn live_tool_output(&self) -> Vec<(String, [String; 2])> {
        self.inner.view.supervisor.tool_output()
    }

    pub(crate) fn local_operations(&self) -> Vec<crate::OperationSnapshot> {
        self.inner.view.supervisor.snapshot(self.agent_name())
    }

    pub(crate) fn agent_name(&self) -> Option<String> {
        self.inner.view.snapshot.borrow().agent_id.clone()
    }

    pub(crate) fn supervisor(&self) -> crate::supervisor::Supervisor {
        self.inner.view.supervisor.clone()
    }

    /// Lightweight projection for clients watching multiple conversations.
    pub fn task_projections(&self) -> Vec<crate::tasks::TaskProjection> {
        self.inner.view.snapshot.borrow().tasks.clone()
    }

    /// Identify pending requests without copying the full transcript.
    pub fn instance_id(&self) -> agentor_protocol::SessionInstanceId {
        self.inner.view.snapshot.borrow().instance_id
    }

    pub fn phase(&self) -> SessionPhase {
        self.inner.view.snapshot.borrow().phase.clone()
    }

    pub fn permissions(&self) -> &crate::permissions::PermissionRequests {
        self.runtime.permissions()
    }

    /// Holds the session's operation slot through approval and process cleanup.
    /// The command uses the mode in effect when it was prepared.
    pub fn prepare_local_command(
        &self,
        command: crate::process::LocalCommand,
    ) -> Result<SessionLocalCommand, RuntimeError> {
        let mut guard = Arc::clone(&self.inner.state)
            .try_lock_owned()
            .map_err(|_| RuntimeError::Busy)?;
        let state = guard.as_mut().ok_or(RuntimeError::Closed)?;
        if state.failed {
            return Err(RuntimeError::ReopenRequired);
        }
        state.sync_mode()?;
        let action_kind = command.action_kind();
        let external_actions = state.log.external_actions(
            &state.session,
            self.inner.view.snapshot.borrow().agent_id.as_deref(),
            None,
        );
        let command = self.permissions().prepare_local_command(
            state.workspace.root().to_path_buf(),
            state.dispatcher.policy(),
            command,
        )?;
        Ok(SessionLocalCommand {
            command,
            action_kind,
            external_actions,
            _guard: guard,
        })
    }

    /// Лента сессии для компонентов, работающих с ней напрямую (попытки,
    /// команда, диагностика). `None`, когда сессия не сохраняется.
    pub fn owner_tape(&self) -> Option<agentor_team::SessionTape> {
        let tape = self.inner.timeline.tape();
        tape.is_saved().then(|| tape.clone())
    }

    /// Подсказка ходу: ждёт в очереди до следующей границы пакета
    /// инструментов; запись `steering_admitted` появляется, когда ход её
    /// принял.
    pub fn steer(
        &self,
        text: String,
        images: Vec<agentor_protocol::ImageRef>,
    ) -> Result<(), RuntimeError> {
        let busy = self.inner.view.snapshot.borrow().active_command.is_some();
        if busy {
            self.pending_input()
                .push_with_images(crate::InputKind::Steer, text, images)
                .map_err(|error| RuntimeError::Persistence(error.to_string()))?;
            return Ok(());
        }
        let command = if images.is_empty() {
            SessionCommand::Send(text)
        } else {
            SessionCommand::SendImages { text, images }
        };
        self.try_submit(command).map(|_| ())
    }

    /// Есть ли ожидающий ход и подсказки в очереди. Подсказки при занятом
    /// ходе живут во внутренней очереди границ пакета (принятие пишет
    /// `steering_admitted` в ленту); источник содержимого — очередь.
    /// Первый флаг — очередь на паузе (после отмены или ошибки хода).
    pub fn queued_input(&self) -> (bool, Vec<agentor_team::PendingMessage>) {
        let (paused, waiting) = self.pending_input().snapshot();
        let waiting = waiting
            .into_iter()
            .map(|message| agentor_team::PendingMessage {
                id: message.id,
                kind: match message.kind {
                    crate::InputKind::Steer => agentor_team::InputKind::Steer,
                    crate::InputKind::Next => agentor_team::InputKind::Next,
                },
                text: message.text,
                images: message.images,
            })
            .collect();
        (paused, waiting)
    }

    /// Берёт первую подсказку из очереди (используется на границе пакета).
    /// Сообщение переходит в подтверждаемые handoffs: `start_pending` забирает его
    /// по id и только после успешной отправки подтверждает.
    pub fn take_queued_input(&self) -> Result<Option<agentor_team::PendingMessage>, RuntimeError> {
        let taken = self
            .pending_input()
            .take_next()
            .map_err(|error| RuntimeError::Persistence(error.to_string()))?;
        Ok(taken.map(|message| agentor_team::PendingMessage {
            id: message.id,
            kind: match message.kind {
                crate::InputKind::Steer => agentor_team::InputKind::Steer,
                crate::InputKind::Next => agentor_team::InputKind::Next,
            },
            text: message.text,
            images: message.images,
        }))
    }

    /// Меняет текст подсказки в очереди.
    pub fn edit_queued_input(&self, id: u64, text: String) -> Result<bool, RuntimeError> {
        self.pending_input()
            .edit(id, text)
            .map_err(|error| RuntimeError::Persistence(error.to_string()))
    }

    /// Убирает подсказку из очереди.
    pub fn remove_queued_input(&self, id: u64) -> Result<bool, RuntimeError> {
        self.pending_input()
            .remove(id)
            .map(|removed| removed.is_some())
            .map_err(|error| RuntimeError::Persistence(error.to_string()))
    }

    fn register_turn_task(&self) -> Result<(TaskKey, crate::tasks::TurnExecution), RuntimeError> {
        let (owner, is_agent) = {
            let snapshot = self.inner.view.snapshot.borrow();
            let agent = snapshot.agent_id.as_ref().filter(|_| self.inner.local_only);
            (
                agent
                    .cloned()
                    .or_else(|| snapshot.session_id.clone())
                    .unwrap_or_else(|| format!("instance {}", snapshot.instance_id.0)),
                agent.is_some(),
            )
        };
        self.with_tasks(|tasks| {
            let (key, execution) = tasks.register_turn(owner, is_agent);
            self.inner
                .view
                .monitor_task((key, execution.handle().clone()), None);
            Ok((key, execution))
        })
    }

    pub fn list_tasks(&self) -> Result<Vec<TaskSummary>, RuntimeError> {
        let mut tasks = self.with_tasks(|tasks| Ok(tasks.list()))?;
        for worker in crate::team_host::worker_handles(&self.coordination()) {
            tasks.extend(worker.with_tasks(|tasks| Ok(tasks.list()))?);
        }
        Ok(tasks)
    }

    /// Full task summaries for one family, in the same order as `list_tasks`.
    pub fn tasks_by_type(&self, task_type: TaskType) -> Result<Vec<TaskSummary>, RuntimeError> {
        let mut tasks = self.list_tasks()?;
        tasks.retain(|task| task.key.task_type() == task_type);
        Ok(tasks)
    }

    pub fn cancel_task(&self, key: TaskKey) -> Result<CancelOutcome, RuntimeError> {
        let result = self.cancel_owned_task(key)?;
        if result != CancelOutcome::NotFound {
            return Ok(result);
        }
        for worker in crate::team_host::worker_handles(&self.coordination()) {
            let result = worker.cancel_owned_task(key)?;
            if result != CancelOutcome::NotFound {
                return Ok(result);
            }
        }
        Ok(CancelOutcome::NotFound)
    }

    fn cancel_owned_task(&self, key: TaskKey) -> Result<CancelOutcome, RuntimeError> {
        self.with_tasks(|tasks| {
            let outcome = tasks.cancel(key);
            if let Some(summary) = tasks.get(key) {
                self.inner
                    .view
                    .observe_task(key, summary.status, summary.started_at.is_some());
            }
            Ok(outcome)
        })
    }

    /// Looks up an ID displayed by a client within a particular task family.
    pub fn task_key(
        &self,
        task_type: TaskType,
        number: usize,
    ) -> Result<Option<TaskKey>, RuntimeError> {
        self.with_tasks(|tasks| Ok(tasks.key_by_number(task_type, number)))
    }

    pub fn prompt_task(&self, key: TaskKey) -> Result<Option<PromptTaskHandle>, RuntimeError> {
        self.with_tasks(|tasks| Ok(tasks.prompt(key)))
    }

    /// Wait without holding the session writer or consuming the captured output.
    pub async fn wait_process(
        &self,
        key: TaskKey,
    ) -> Result<
        Option<Arc<crate::tasks::TaskOutcome<serde_json::Value, serde_json::Value>>>,
        RuntimeError,
    > {
        let Some(handle) = self.with_tasks(|tasks| Ok(tasks.process(key)))? else {
            return Ok(None);
        };
        Ok(Some(handle.wait().await))
    }

    pub fn workflow_task(&self, key: TaskKey) -> Result<Option<WorkflowTaskHandle>, RuntimeError> {
        self.with_tasks(|tasks| Ok(tasks.workflow(key)))
    }

    pub fn current_compaction(&self) -> Result<Option<CompactionTaskHandle>, RuntimeError> {
        self.with_tasks(|tasks| Ok(tasks.compaction().current().cloned()))
    }

    pub fn start_background_prompt(
        &self,
        prompt: &str,
    ) -> Result<(TaskKey, PromptTaskHandle), RuntimeError> {
        Handle::try_current().map_err(|_| RuntimeError::NoExecutor)?;
        self.start_tracked_task(ExternalActionKind::BackgroundPrompt, |tasks| {
            Ok(tasks.start_prompt(prompt)?)
        })
    }

    pub fn start_workflow_check(
        &self,
        path: PathBuf,
    ) -> Result<(TaskKey, WorkflowTaskHandle), RuntimeError> {
        Handle::try_current().map_err(|_| RuntimeError::NoExecutor)?;
        self.start_tracked_task(ExternalActionKind::WorkflowCheck, |tasks| {
            Ok(tasks.start_workflow_check(path))
        })
    }

    pub fn start_compaction(
        &self,
        count: NonZeroUsize,
    ) -> Result<(TaskKey, CompactionTaskHandle), RuntimeError> {
        Handle::try_current().map_err(|_| RuntimeError::NoExecutor)?;
        self.with_idle(|state| {
            self.start_tracked_task(ExternalActionKind::Compaction, |tasks| {
                Ok(tasks.start_compaction(&state.session, count)?)
            })
        })
    }

    fn start_tracked_task<T: Send + Sync + 'static, E: Send + Sync + 'static>(
        &self,
        kind: ExternalActionKind,
        start: impl FnOnce(
            &mut TaskService,
        ) -> Result<(TaskKey, agentor_tasks::TaskHandle<T, E>), RuntimeError>,
    ) -> Result<(TaskKey, agentor_tasks::TaskHandle<T, E>), RuntimeError> {
        self.with_tasks(|tasks| {
            let attempt = self
                .inner
                .task_attempts
                .clone()
                .map(|mut scope| {
                    if let Some(goal) = self.inner.view.goal.borrow().as_ref() {
                        scope.set_goal(goal.id, goal.revision);
                    }
                    scope.begin(kind, agentor_protocol::CommandExecution::Background, None)
                })
                .transpose()
                .map_err(|error| RuntimeError::Persistence(error.to_string()))?;
            match start(tasks) {
                Ok(task) => Ok(self.inner.view.monitor_task(task, attempt)),
                Err(error) => {
                    if let Some(attempt) = attempt {
                        attempt.finish_turn(ExternalActionStatus::Failed);
                    }
                    Err(error)
                }
            }
        })
    }

    pub fn install_compaction(
        &self,
        key: TaskKey,
    ) -> Result<Option<agentor_core::CompactionSnapshot>, RuntimeError> {
        self.with_idle(|state| {
            let installed =
                self.with_tasks(|tasks| Ok(tasks.install_compaction(&mut state.session, key)?))?;
            if installed.is_some() {
                state.save_compaction(&self.inner.view)?;
            }
            Ok(installed)
        })
    }

    pub fn install_summary(
        &self,
        count: NonZeroUsize,
        summary: String,
    ) -> Result<(), RuntimeError> {
        self.with_idle(|state| {
            compaction::install_summary(&mut state.session, count, summary)?;
            state.save_compaction(&self.inner.view)
        })
    }

    pub fn clear_compaction(&self) -> Result<CompactionClearOutcome, RuntimeError> {
        self.with_idle(|state| {
            let outcome = state.session.clear_compaction();
            if outcome == CompactionClearOutcome::Cleared {
                state.save_compaction(&self.inner.view)?;
            }
            Ok(outcome)
        })
    }

    pub async fn generate_compaction(&self, count: NonZeroUsize) -> Result<(), RuntimeError> {
        let mut state = self
            .inner
            .state
            .try_lock()
            .map_err(|_| RuntimeError::Busy)?;
        let state = Self::idle_state(&mut state)?;
        compaction::generate_and_install(
            &mut state.session,
            count,
            state.provider.as_ref(),
            &CancellationToken::new(),
        )
        .await?;
        state.save_compaction(&self.inner.view)
    }

    /// Summarize older completed turns with the current session model. The latest
    /// completed turn and the saved transcript remain intact. Returns whether
    /// there was new history to compact.
    pub async fn compact_recent(&self) -> Result<bool, RuntimeError> {
        let mut state = self
            .inner
            .state
            .try_lock()
            .map_err(|_| RuntimeError::Busy)?;
        let state = Self::idle_state(&mut state)?;
        if compaction::compact_recent(&mut state.session, state.provider.as_ref()).await? {
            state.save_compaction(&self.inner.view)?;
            return Ok(true);
        }
        Ok(false)
    }

    pub fn context_report(&self) -> Result<Option<ContextReport>, RuntimeError> {
        self.context_status().map(|(_, report)| report)
    }

    /// Provider-reported totals across this runtime's sessions and workers,
    /// including completed/closed workers and automatic summaries.
    pub fn runtime_usage(&self) -> agentor_model::TokenUsage {
        *self
            .runtime
            .coordination
            .usage()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
    }

    /// Subscribe to context estimates and provider counts without locking the active turn.
    pub fn subscribe_context(&self) -> watch::Receiver<Option<ContextReport>> {
        self.inner.view.context.subscribe()
    }

    /// Observe the current goal, including changes made by the running model.
    pub fn subscribe_goal(&self) -> watch::Receiver<Option<GoalSnapshot>> {
        self.inner.view.goal.subscribe()
    }

    /// Short label for a process or wakeup in this session's task projection.
    /// The task registry owns it so it does not depend on a separate UI cache.
    pub fn process_label(&self, id: crate::tasks::TaskIdentity) -> Option<String> {
        if !matches!(
            id.task_type,
            crate::tasks::TaskType::Process | crate::tasks::TaskType::Wakeup
        ) {
            return None;
        }
        let mut tasks = self.inner.tasks.try_lock().ok()?;
        let tasks = tasks.as_mut()?;
        let key = tasks.key_by_number(id.task_type, id.local_number)?;
        if key.identity() != id {
            return None;
        }
        Some(tasks.get(key)?.info.initiator.clone())
    }

    /// Configured model window and the last request's usage, read together while idle.
    pub fn context_status(&self) -> Result<(Option<u64>, Option<ContextReport>), RuntimeError> {
        let state = self
            .inner
            .state
            .try_lock()
            .map_err(|_| RuntimeError::Busy)?;
        let session = &state.as_ref().ok_or(RuntimeError::Closed)?.session;
        Ok((
            session.context_window_tokens(),
            session.last_context_report().copied(),
        ))
    }

    /// Runs a synchronous file-history operation while the session is idle,
    /// with the same workspace and policy that model tools use.
    pub(crate) fn with_file_history<T>(
        &self,
        may_write: bool,
        operation: impl FnOnce(Option<&mut FileHistory>, &Workspace, PermissionPolicy) -> T,
    ) -> Result<T, RuntimeError> {
        self.with_idle(|state| {
            if may_write && state.history.is_some() {
                state.invalidate_goal_evidence(&self.inner.view)?;
            }
            Ok(operation(
                state.history.as_mut(),
                &state.workspace,
                state.dispatcher.policy(),
            ))
        })
    }

    /// The conditions this session runs under, as its model reads them with
    /// `session_inspect`: the client, the role, the profile, the model with
    /// the reason it was selected, access mode and trust. Reading changes
    /// nothing. `Busy` while a turn holds the session.
    pub fn inspect_session(&self) -> Result<agentor_protocol::SessionProjection, RuntimeError> {
        let state = self
            .inner
            .state
            .try_lock()
            .map_err(|_| RuntimeError::Busy)?;
        Ok(state
            .as_ref()
            .ok_or(RuntimeError::Closed)?
            .dispatcher
            .session_projection())
    }

    pub fn permission_policy(&self) -> Result<PermissionPolicy, RuntimeError> {
        let state = self
            .inner
            .state
            .try_lock()
            .map_err(|_| RuntimeError::Busy)?;
        let state = state.as_ref().ok_or(RuntimeError::Closed)?;
        Ok(state
            .dispatcher
            .policy()
            .with_mode(read_mode(&self.inner.mode)?))
    }

    pub(crate) fn with_tasks<T>(
        &self,
        operation: impl FnOnce(&mut TaskService) -> Result<T, RuntimeError>,
    ) -> Result<T, RuntimeError> {
        let mut tasks = self.inner.tasks.lock().map_err(|_| RuntimeError::Closed)?;
        let tasks = tasks.as_mut().ok_or(RuntimeError::Closed)?;
        self.inner.span.in_scope(|| operation(tasks))
    }

    pub(crate) fn trust_session(
        &self,
        project: &Arc<crate::instructions::WorkspaceInstructions>,
        save: impl FnOnce() -> Result<(), RuntimeError>,
    ) -> Result<(), RuntimeError> {
        self.with_idle(|state| {
            if self.coordination().has_live_coding_worker() {
                return Err(RuntimeError::Busy);
            }
            let workspace = state.workspace.clone();
            state
                .dispatcher
                .trust_session(
                    &mut state.session,
                    |session| {
                        if project.enabled() {
                            crate::instructions::attach_scoped(session, &workspace, project, true);
                        }
                        Ok(())
                    },
                    || save().map_err(|error| ToolHostError::Persistence(error.to_string())),
                )
                .map_err(RuntimeError::from)?;
            state.observe_conditions();
            Ok(())
        })
    }

    pub async fn manage_mcp(&self, command: &str) -> Result<serde_json::Value, RuntimeError> {
        let mut guard = self
            .inner
            .state
            .try_lock()
            .map_err(|_| RuntimeError::Busy)?;
        let state = Self::idle_state(&mut guard)?;
        let operation: std::pin::Pin<
            Box<dyn Future<Output = Result<serde_json::Value, ToolHostError>> + Send + '_>,
        > = Box::pin(state.dispatcher.manage_mcp(command));
        Ok(operation.await?)
    }

    pub fn set_permission_mode(&self, mode: PermissionMode) -> Result<(), RuntimeError> {
        self.change_mode(mode, || Ok(()))
    }

    pub(crate) fn change_mode(
        &self,
        mode: PermissionMode,
        save: impl FnOnce() -> Result<(), RuntimeError>,
    ) -> Result<(), RuntimeError> {
        let mut current = self.inner.mode.lock().map_err(|_| RuntimeError::Closed)?;
        let previous = current.ok_or(RuntimeError::Closed)?;
        if self.inner.local_only && previous != mode {
            return Err(tools::SetPermissionModeError::LocalOnly.into());
        }
        save()?;
        *current = Some(mode);
        if previous != mode {
            let reason = agentor_protocol::StaleReason::ConditionsChanged;
            self.inner.next_model.invalidate(reason);
            self.inner.settings.invalidate(reason);
        }
        // If a turn owns the dispatcher, it will refresh at the next boundary.
        if let Ok(mut state) = self.inner.state.try_lock()
            && let Some(state) = state.as_mut()
        {
            state
                .dispatcher
                .set_permission_mode(&mut state.session, mode)?;
        }
        Ok(())
    }

    /// Create the local team and bind its coordinator to this idle session.
    pub fn create_team(
        &self,
        goal: &str,
        home: Option<PathBuf>,
        config: Option<PathBuf>,
        profile: Option<String>,
    ) -> Result<(), agentor_team::CoordinationError> {
        let mut guard = self
            .inner
            .state
            .try_lock()
            .map_err(|_| RuntimeError::Busy)
            .map_err(host_error)?;
        let state = Self::idle_state(&mut guard).map_err(host_error)?;
        let coordination = self.runtime().coordination();
        if self.inner.view.snapshot.borrow().agent_id.is_some() {
            return Err(agentor_team::CoordinationError::AlreadyBound);
        }
        coordination.team().create(goal)?;
        let team = coordination.team().shared_team()?;
        let mailbox = AgentMailbox::coordinator(team);
        let id = mailbox.instance_id().0.clone();
        if state.dispatcher.delegation().is_some() {
            state
                .dispatcher
                .attach_mailbox(&mut state.session, mailbox)
                .map_err(|error| host_error(RuntimeError::from(error)))?;
        } else {
            let delegation = coordination.model_delegate(home, config, profile);
            state
                .dispatcher
                .attach_delegation(&mut state.session, Some(mailbox), Arc::new(delegation))
                .map_err(|error| host_error(RuntimeError::from(error)))?;
        }
        self.inner
            .view
            .update(|snapshot| snapshot.agent_id = Some(id));
        Ok(())
    }

    pub(crate) fn retain_coordinator(
        &self,
        previous: &Self,
        profile: Option<String>,
    ) -> Result<(), RuntimeError> {
        let guard = previous
            .inner
            .state
            .try_lock()
            .map_err(|_| RuntimeError::Busy)?;
        let Some(previous) = guard
            .as_ref()
            .ok_or(RuntimeError::Closed)?
            .dispatcher
            .delegation()
        else {
            return Ok(());
        };
        let settings = agentor_team::coordination::host::model_delegation(previous.host.as_ref())
            .ok_or(RuntimeError::Closed)?;
        let (home, config) = settings.paths();
        drop(guard);
        let coordination = self.runtime().coordination();
        let team = coordination
            .team()
            .shared_team()
            .map_err(|_| RuntimeError::Closed)?;
        let mailbox = AgentMailbox::coordinator(team);
        let id = mailbox.instance_id().0.clone();
        let delegation = coordination.model_delegate(home, config, profile);
        self.with_idle(|state| {
            state.dispatcher.attach_delegation(
                &mut state.session,
                Some(mailbox),
                Arc::new(delegation),
            )?;
            self.inner
                .view
                .snapshot
                .send_modify(|snapshot| snapshot.agent_id = Some(id));
            Ok(())
        })
    }

    pub fn goal(&self) -> Result<Option<GoalSnapshot>, RuntimeError> {
        let state = self
            .inner
            .state
            .try_lock()
            .map_err(|_| RuntimeError::Busy)?;
        Ok(state
            .as_ref()
            .ok_or(RuntimeError::Closed)?
            .session
            .goal()
            .map(agentor_core::Goal::snapshot))
    }

    pub fn set_goal(&self, outcome: &str) -> Result<GoalSnapshot, RuntimeError> {
        self.with_idle(|state| {
            let goal = goal::set_outcome(&mut state.session, outcome)?;
            state.save_goal(&self.inner.view, &goal)?;
            state.log.suggest_title(&goal.spec.outcome);
            Ok(goal)
        })
    }

    pub fn transition_goal(
        &self,
        transition: GoalTransition,
    ) -> Result<Option<GoalSnapshot>, RuntimeError> {
        self.with_idle(|state| {
            let goal =
                goal::transition(&mut state.session, transition).map_err(GoalUpdateError::from)?;
            if let Some(goal) = &goal {
                state.save_goal(&self.inner.view, goal)?;
            }
            Ok(goal)
        })
    }

    fn with_idle<T>(
        &self,
        operation: impl FnOnce(&mut LiveSession) -> Result<T, RuntimeError>,
    ) -> Result<T, RuntimeError> {
        let mut state = self
            .inner
            .state
            .try_lock()
            .map_err(|_| RuntimeError::Busy)?;
        let state = Self::idle_state(&mut state)?;
        state.sync_mode()?;
        operation(state)
    }

    fn idle_state(state: &mut Option<LiveSession>) -> Result<&mut LiveSession, RuntimeError> {
        let state = state.as_mut().ok_or(RuntimeError::Closed)?;
        if state.failed {
            return Err(RuntimeError::ReopenRequired);
        }
        if state.pending.is_some() {
            return Err(RuntimeError::WaitingForAnswer);
        }
        Ok(state)
    }

    /// Starts a turn and returns immediately. Requires an active Tokio runtime.
    pub fn send_message(&self, message: String) -> Result<RunningTurn, RuntimeError> {
        self.try_submit(SessionCommand::Send(message))
    }

    /// Validates and saves an answer, then continues the original turn.
    pub fn answer_question(&self, answer: AnswerQuestion) -> Result<RunningTurn, RuntimeError> {
        self.try_submit(SessionCommand::Answer(answer))
    }

    /// Continues a session whose answer was recorded before it was opened.
    pub fn resume(&self) -> Result<RunningTurn, RuntimeError> {
        self.try_submit(SessionCommand::Resume)
    }

    /// Drives a turn on the caller's task. The caller should request
    /// cancellation through `token` and await completion. Dropping the future
    /// during execution requires reopening the session.
    pub async fn execute_turn(
        &self,
        command: SessionCommand,
        token: &CancellationToken,
    ) -> Result<CommandResult, RuntimeError> {
        let token = token.child_token();
        let command = TurnCommand::Client(command);
        let (id, receiver) = self.reserve(&command, &token, false, None)?;
        let mut slot = receiver.await.map_err(|_| RuntimeError::Cancelled)?;
        let state = slot.state()?;
        let view = self.inner.view.for_command(id);
        state.sync_mode()?;
        state.begin_once(id, &command, None)?;
        let mut guard = ScopedTurn {
            state,
            view: &view,
            finished: false,
        };
        let result = guard
            .state
            .run(
                command,
                &view,
                &token,
                CancelRecovery::Abort,
                RunOptions {
                    admission: None,
                    handoff: None,
                    mode: None,
                    suspend: None,
                    reconfigure: &self.inner.reconfigure,
                },
            )
            .instrument(self.inner.span.clone())
            .await;
        guard.state.settle_once();
        guard.finished = true;
        result
    }

    /// Whether the failed command left the dialogue ready for another prompt.
    /// Never automatically replay a failed turn: tools may already have run.
    pub fn can_continue_after(&self, error: &RuntimeError) -> bool {
        matches!(
            error,
            RuntimeError::Cancelled
                | RuntimeError::NextModel(_)
                | RuntimeError::Session(
                    SessionError::Model(_)
                        | SessionError::Context(_)
                        | SessionError::ScopedInstructions(_)
                        | SessionError::InvalidResponse
                        | SessionError::IncompleteAssignment(_)
                        | SessionError::NoProgress(_)
                )
        ) && matches!(self.phase(), SessionPhase::Idle)
    }
}

type SaveMode = Box<dyn FnOnce() -> Result<(), RuntimeError> + Send>;

struct QueuedMode {
    value: PermissionMode,
    save: SaveMode,
}

/// The selected mode outlives a turn or a dispatcher replacement. `None`
/// means the session was closed; persistence and selection are serialized.
pub(crate) type LiveMode = Arc<Mutex<Option<PermissionMode>>>;

pub(crate) fn read_mode(mode: &LiveMode) -> Result<PermissionMode, RuntimeError> {
    mode.lock()
        .map_err(|_| RuntimeError::Closed)?
        .ok_or(RuntimeError::Closed)
}

enum CancelRecovery {
    Abort,
    KeepCheckpoint,
}

struct ScopedTurn<'a> {
    state: &'a mut LiveSession,
    view: &'a View,
    finished: bool,
}

impl Drop for ScopedTurn<'_> {
    fn drop(&mut self) {
        if !self.finished {
            self.state.failed = true;
            self.state.log.leave_turn();
            self.view.publish(CommandChange::Ended, |snapshot| {
                snapshot.phase = SessionPhase::Failed;
                snapshot.active_tool = None;
            });
        }
    }
}

struct LiveSession {
    mode: LiveMode,
    tasks: Arc<Mutex<Option<TaskService>>>,
    session: Session,
    provider: Arc<dyn ModelProvider>,
    workspace: Workspace,
    log: SessionLog,
    /// What the turn being recovered was started with.
    resume: Option<agentor_protocol::ResumePoint>,
    pending: Option<QuestionCheckpoint>,
    execution: Execution,
    dispatcher: Dispatcher,
    restored: bool,
    failed: bool,
    history: Option<FileHistory>,
    active_reconfigure: Option<Arc<Mutex<Option<PreparedModel>>>>,
    prepare_once: Option<next_model::PrepareOnce>,
    /// The conversation's own model while a one-time choice answers.
    displaced: Option<next_model::Displaced>,
}

impl LiveSession {
    fn sync_mode(&mut self) -> Result<(), RuntimeError> {
        let mode = read_mode(&self.mode)?;
        self.dispatcher
            .set_permission_mode(&mut self.session, mode)?;
        Ok(())
    }

    fn invalidate_goal_evidence(&mut self, view: &View) -> Result<(), RuntimeError> {
        let Some(goal) = self
            .session
            .goal()
            .filter(|goal| goal.has_assignment() && goal.status() == goal::GoalStatus::Active)
        else {
            return Ok(());
        };
        let floor = self
            .log
            .external_actions(&self.session, None, None)
            .map(|attempts| attempts.actions())
            .transpose()
            .map_err(|error| RuntimeError::Persistence(error.to_string()))?
            .and_then(|actions| actions.last().map(|action| action.number()));
        let snapshot = goal.snapshot();
        if snapshot.verification.is_some()
            || snapshot
                .progress
                .iter()
                .any(|p| p.status == agentor_core::CriterionStatus::Verified)
            || snapshot
                .plan_progress
                .iter()
                .any(|p| p.status == agentor_core::CriterionStatus::Verified)
            || floor > snapshot.checks_after
        {
            let mut next =
                agentor_core::Goal::from_snapshot(snapshot).map_err(GoalUpdateError::from)?;
            next.invalidate_checks(floor);
            let snapshot = next.snapshot();
            self.session.set_goal(next);
            self.save_goal(view, &snapshot)?;
        }
        Ok(())
    }

    fn save_goal(&mut self, view: &View, goal: &GoalSnapshot) -> Result<(), RuntimeError> {
        let saved = self.log.save_goal(goal);
        self.changed(view, saved)?;
        view.update_goal(goal.clone());
        Ok(())
    }

    /// Saves the summary the session uses now, or that it has none.
    fn save_compaction(&mut self, view: &View) -> Result<(), RuntimeError> {
        let saved = self
            .log
            .save_compaction(self.session.compaction_snapshot().as_ref());
        self.changed(view, saved)?;
        Ok(())
    }

    /// A change that was made in memory but not saved stops the session: it
    /// must be reopened from what is on the tape.
    fn changed(&mut self, view: &View, saved: Result<(), SaveError>) -> Result<(), RuntimeError> {
        saved.map_err(|error| {
            self.failed = true;
            view.publish(CommandChange::Ended, |snapshot| {
                snapshot.phase = SessionPhase::Failed
            });
            error.into()
        })
    }

    fn validate(&self, command: &TurnCommand) -> Result<(), RuntimeError> {
        if self.failed {
            return Err(RuntimeError::ReopenRequired);
        }
        if matches!(command, TurnCommand::Recover) {
            return if self.can_resume()? {
                Ok(())
            } else {
                Err(RuntimeError::NoRecordedAnswer)
            };
        }
        let (TurnCommand::Client(command) | TurnCommand::Recoverable(command)) = command else {
            return if self.pending.is_none() {
                Ok(())
            } else {
                Err(RuntimeError::WaitingForAnswer)
            };
        };
        match (command, &self.pending) {
            (
                SessionCommand::Send(_)
                | SessionCommand::SendImages { .. }
                | SessionCommand::UseSkill { .. },
                Some(checkpoint),
            ) if checkpoint.answer.is_none() => Err(RuntimeError::WaitingForAnswer),
            (SessionCommand::Answer(answer), Some(checkpoint)) if checkpoint.answer.is_none() => {
                Ok(checkpoint.question.validate_answer(answer)?)
            }
            (SessionCommand::Resume, Some(checkpoint)) if checkpoint.answer.is_some() => Ok(()),
            (SessionCommand::Answer(_) | SessionCommand::Resume, _) => {
                Err(RuntimeError::NoRecordedAnswer)
            }
            (
                SessionCommand::Send(_)
                | SessionCommand::SendImages { .. }
                | SessionCommand::UseSkill { .. },
                _,
            ) => Ok(()),
        }
    }

    /// Takes the conversation and records the start of the turn.
    fn begin(
        &mut self,
        view: &View,
        admission: Option<agentor_protocol::AttemptId>,
        question: Option<agentor_protocol::QuestionId>,
        (recover, recoverable): (bool, bool),
    ) -> Result<Option<ExternalActions>, RuntimeError> {
        if let Err(error) = self.log.claim() {
            // Only another client's change makes this copy of the dialogue
            // stale; a busy conversation can be tried again.
            self.failed = matches!(error, SaveError::Changed);
            return Err(error.into());
        }
        self.resume = None;
        if recover {
            if !self.can_resume()? {
                return Err(RuntimeError::NoRecordedAnswer);
            }
            self.resume = self.log.interrupted_step().map(|step| step.resume.clone());
        }
        self.dispatcher.settle_mail(&self.session)?;
        let mut actions = self.log.external_actions(
            &self.session,
            view.snapshot.borrow().agent_id.as_deref(),
            view.command_id,
        );
        if let Some(actions) = &mut actions {
            actions.queued_under(admission);
        }
        Ok(self.log.begin_turn(actions, question, recoverable)?)
    }

    async fn run(
        &mut self,
        command: TurnCommand,
        view: &View,
        token: &CancellationToken,
        cancelled: CancelRecovery,
        options: RunOptions<'_>,
    ) -> Result<CommandResult, RuntimeError> {
        let RunOptions {
            admission,
            handoff,
            mode,
            reconfigure,
            ..
        } = options;
        if token.is_cancelled() {
            view.publish(CommandChange::Ended, |_| {});
            return Err(RuntimeError::Cancelled);
        }
        if let Some(pending) = reconfigure
            .lock()
            .ok()
            .and_then(|mut pending| pending.take())
        {
            let PreparedModel {
                session,
                provider,
                dispatcher,
                history,
                commit,
            } = pending;
            commit(&mut self.session).map_err(RuntimeError::Persistence)?;
            self.session.reconfigure(session)?;
            self.provider = provider;
            let previous = std::mem::replace(&mut self.dispatcher, dispatcher);
            self.dispatcher.adopt_proposals(&previous);
            self.history = history;
            self.dispatcher.sampling =
                Some((self.provider.clone(), self.session.model().to_owned()));
        }
        self.sync_mode()?;
        let recover = matches!(command, TurnCommand::Recover);
        let recoverable = recover
            || matches!(
                command,
                TurnCommand::Client(
                    SessionCommand::Send(_)
                        | SessionCommand::SendImages { .. }
                        | SessionCommand::UseSkill { .. }
                ) | TurnCommand::Recoverable(
                    SessionCommand::Send(_)
                        | SessionCommand::SendImages { .. }
                        | SessionCommand::UseSkill { .. }
                )
            );
        let question = self
            .pending
            .as_ref()
            .map(|checkpoint| checkpoint.question.id);
        let actions = self
            .begin(view, admission, question, (recover, recoverable))
            .inspect_err(|_| {
                // Nothing ran: the conversation is free for its other client.
                self.log.release();
                view.publish(CommandChange::Ended, |_| {});
            })?;
        if let Some(command) = view.command_id {
            let instance = view.snapshot.borrow().instance_id;
            self.dispatcher.scope_permissions(instance, command);
        }
        // A worker can spend hours alternating short tools and short requests.
        // Keep its review clock across those transitions, scoped to this turn.
        let worker = self.dispatcher.is_local_only().then(|| {
            view.supervisor
                .start("worker_turn", None, self.log.attempt())
        });
        let mut result = self
            .execute(
                command,
                view,
                token,
                actions,
                RunOptions {
                    admission: None,
                    handoff,
                    mode,
                    reconfigure,
                    suspend: options.suspend,
                },
                &|activity| {
                    if let Some(worker) = &worker {
                        worker.activity();
                    }
                    view.observe(activity);
                },
            )
            .await;
        let suspended = matches!(result, Err(RuntimeError::Cancelled))
            && self.log.stands_at_request()
            && options
                .suspend
                .is_some_and(|flag| flag.load(std::sync::atomic::Ordering::Acquire));
        if let Err(error) = &result {
            // Decided before the question is given up below.
            let status = if question.is_some() && self.log.invoked_tool() && self.pending.is_some()
            {
                ExternalActionStatus::EffectsUnconfirmed
            } else if matches!(error, RuntimeError::Cancelled) {
                ExternalActionStatus::Cancelled
            } else {
                ExternalActionStatus::Failed
            };
            // An interrupted turn (suspended at a model request, or one whose
            // state could not be saved) keeps its start open: recovery tells
            // the cases apart by the records that are missing.
            let open = suspended || matches!(error, RuntimeError::Persistence(_));
            if suspended {
                let _ = self.session.interrupt_turn();
            } else if matches!(error, RuntimeError::Persistence(_)) {
                self.failed = true;
            } else {
                // A partially executed turn may have durable tool effects already.
                // Preserve a recorded answer for a restored checkpoint; otherwise
                // commit the consistent prefix available after aborting.
                let abort_on_cancel = matches!(cancelled, CancelRecovery::Abort)
                    && token.is_cancelled()
                    && matches!(error, RuntimeError::Cancelled);
                let policy_paused = matches!(
                    error,
                    RuntimeError::Session(
                        SessionError::IncompleteAssignment(_) | SessionError::NoProgress(_)
                    )
                );
                if self.pending.is_some()
                    && self.log.is_persistent()
                    && !abort_on_cancel
                    && !policy_paused
                {
                    self.failed = true;
                } else {
                    let dismissed = match self.pending.take() {
                        Some(_) => self.log.question_dismissed(),
                        None => Ok(()),
                    };
                    if let Err(error) = dismissed
                        .map_err(RuntimeError::from)
                        .and_then(|()| Ok(self.session.interrupt_turn()?))
                    {
                        self.failed = true;
                        result = Err(RuntimeError::Persistence(error.to_string()));
                    }
                }
            }
            if open || matches!(result, Err(RuntimeError::Persistence(_))) {
                self.log.leave_turn();
            } else if let Err(error) = self.log.end_turn(status, &[]) {
                self.failed = true;
                result = Err(error.into());
            }
            view.publish(CommandChange::Ended, |snapshot| {
                snapshot.phase = if self.failed {
                    SessionPhase::Failed
                } else {
                    SessionPhase::Idle
                };
                snapshot.active_tool = None;
            });
        }
        if !self.failed && self.dispatcher.settle_mail(&self.session).is_err() {
            // The transcript is already durable. Retry reconciliation at the next
            // admission rather than failing or replaying a committed command.
            agentor_diagnostics::warn!(event = "mail_settlement_deferred");
        }
        result
    }

    async fn execute(
        &mut self,
        command: TurnCommand,
        view: &View,
        token: &CancellationToken,
        actions: Option<ExternalActions>,
        options: RunOptions<'_>,
        observe: &(dyn Fn(Activity<'_>) + Send + Sync),
    ) -> Result<CommandResult, RuntimeError> {
        let RunOptions {
            handoff,
            mode,
            reconfigure,
            ..
        } = options;
        let wakes = &view.wakes;
        let command = match command {
            TurnCommand::Recoverable(command) => TurnCommand::Client(command),
            command => command,
        };
        match command {
            TurnCommand::Recoverable(_) => unreachable!(),
            TurnCommand::Recover => {
                let resume = self.resume.take().ok_or(RuntimeError::NoRecordedAnswer)?;
                self.execution.resume_model_step(
                    &mut self.session,
                    &mut self.dispatcher,
                    resume,
                )?;
                self.restored = false;
                self.active_reconfigure = Some(Arc::clone(reconfigure));
                view.publish(CommandChange::Started, |snapshot| {
                    snapshot.phase = SessionPhase::Running
                });
            }
            TurnCommand::Wake(wake) => {
                self.session.start_wakeup(wake.notice())?;
                self.dispatcher.reset_turn();
                self.execution = Execution::default();
                if wake.assigned {
                    self.execution.resume_wakeup(&self.session);
                }
                self.active_reconfigure = Some(Arc::clone(reconfigure));
                self.restored = false;
                view.publish(CommandChange::Started, |snapshot| {
                    snapshot.phase = SessionPhase::Running;
                });
            }
            TurnCommand::Client(
                command @ (SessionCommand::Send(_)
                | SessionCommand::SendImages { .. }
                | SessionCommand::UseSkill { .. }),
            ) => {
                wakes.user_turn();
                let (message, images, activation) = match command {
                    SessionCommand::Send(message) => (message, vec![], None),
                    SessionCommand::SendImages { text, images } => (text, images, None),
                    SessionCommand::UseSkill { id, arguments } => (
                        format!("/skill {id} {arguments}").trim_end().to_owned(),
                        vec![],
                        Some(self.dispatcher.prepare_skill(&id, &arguments)?),
                    ),
                    _ => unreachable!(),
                };
                if let Some(checkpoint) = &self.pending {
                    crate::execution::recover_question(
                        &mut self.session,
                        checkpoint,
                        true,
                        token,
                        &mut self.log,
                    )
                    .map_err(|error| RuntimeError::Persistence(error.to_string()))?;
                    self.session.interrupt_turn()?;
                    self.pending = None;
                    // The turn that asked is over, and so is its model choice.
                    self.settle_once();
                    if self.failed {
                        return Err(RuntimeError::ReopenRequired);
                    }
                }
                if let Some(mode) = mode {
                    let mut current = self.mode.lock().map_err(|_| RuntimeError::Closed)?;
                    if *current != Some(mode.value) {
                        if self.dispatcher.is_local_only() {
                            return Err(tools::SetPermissionModeError::LocalOnly.into());
                        }
                        (mode.save)()?;
                        *current = Some(mode.value);
                    }
                }
                self.log.user_message(&message, &images)?;
                self.session.start_with_images(message, images)?;
                self.dispatcher.reset_turn();
                if let Some(activation) = activation {
                    self.dispatcher.activate_skill(activation);
                }
                let guidance =
                    handoff.map_or_else(Vec::new, |id| view.input.replacement_guidance(id));
                for item in &guidance {
                    self.session
                        .steer_with_images(item.text.clone(), item.images.clone())?;
                    self.log.steering_admitted(&item.text, &item.images)?;
                }
                self.execution = Execution::default();
                self.active_reconfigure = Some(Arc::clone(reconfigure));
                self.execution.reconfigure = Some(PendingReconfigure {
                    shared: Arc::clone(reconfigure),
                    applied: None,
                    external_actions: None,
                });
                self.restored = false;
                view.publish(CommandChange::Started, |snapshot| {
                    snapshot.phase = SessionPhase::Running;
                });
                if let Some(id) = handoff {
                    let ids = std::iter::once(id)
                        .chain(guidance.iter().map(|item| item.id))
                        .collect::<Vec<_>>();
                    view.input
                        .acknowledge(&ids)
                        .map_err(|error| RuntimeError::Persistence(error.to_string()))?;
                }
                if token.is_cancelled() {
                    return Err(RuntimeError::Cancelled);
                }
            }
            TurnCommand::Client(command @ (SessionCommand::Answer(_) | SessionCommand::Resume)) => {
                let checkpoint = self
                    .pending
                    .as_mut()
                    .ok_or(RuntimeError::NoRecordedAnswer)?;
                if let SessionCommand::Answer(answer) = &command {
                    self.log
                        .answer(checkpoint, answer.clone())
                        .map_err(|error| RuntimeError::Persistence(error.to_string()))?;
                }
                crate::execution::recover_question(
                    &mut self.session,
                    checkpoint,
                    self.restored,
                    token,
                    &mut self.log,
                )
                .map_err(|error| match error {
                    ContinueError::Session(SessionError::Model(ModelError::Cancelled)) => {
                        RuntimeError::Cancelled
                    }
                    ContinueError::Session(error) => RuntimeError::Session(error),
                    error => RuntimeError::Persistence(error.to_string()),
                })?;
                if let Some(activation) = &checkpoint.skill_activation {
                    self.dispatcher.activate_skill(activation.clone());
                }
                self.execution.resume_assignment(&self.session, checkpoint);
                self.restored = false;
                view.publish(CommandChange::Started, |snapshot| {
                    snapshot.phase = SessionPhase::Running
                });
            }
        }
        self.execution.set_external_actions(actions);
        if self.execution.reconfigure.is_none()
            && let Some(shared) = &self.active_reconfigure
        {
            self.execution.reconfigure = Some(PendingReconfigure {
                shared: Arc::clone(shared),
                applied: None,
                external_actions: None,
            });
        }
        if let Some(pending) = self.execution.reconfigure.as_mut() {
            pending.external_actions = self
                .log
                .external_actions(&self.session, None, None)
                .map(ExternalActions::without_goal);
        }
        self.execution.yield_allowed = wakes.allowed();
        self.execution.input = view.input.clone();
        self.execution.set_context_observer(view.context.clone());
        let goal_view = view.clone();
        self.execution
            .set_goal_observer(move |goal| goal_view.update_goal(goal));
        let outcome = self
            .execution
            .advance(
                &mut self.session,
                self.provider.as_ref(),
                &mut self.dispatcher,
                crate::execution::TurnStorage {
                    history: self.history.as_mut(),
                    log: Some(&mut self.log),
                    mode: Some(&self.mode),
                },
                token,
                observe,
            )
            .await
            .map_err(|error| match error {
                SessionError::Model(ModelError::Cancelled) => RuntimeError::Cancelled,
                SessionError::Persistence(error) => RuntimeError::Persistence(error),
                SessionError::Output(error)
                    if error
                        .get_ref()
                        .is_some_and(|source| source.is::<SaveError>()) =>
                {
                    RuntimeError::Persistence(error.to_string())
                }
                error => RuntimeError::Session(error),
            })?;
        match outcome {
            TurnOutcome::Finished(finish_reason) => {
                let yielded = self.dispatcher.take_yield();
                let verified = self.execution.take_verified_goal();
                let completed_goal = verified.as_ref().map(agentor_core::Goal::snapshot);
                // Yield ends on a tool result, not an assistant answer: there is
                // no final answer to validate and nothing to remember.
                let mut result = if yielded.is_some() {
                    self.log
                        .end_turn(ExternalActionStatus::Completed, &[])
                        .map(|()| None)?
                } else {
                    finish_turn(
                        &mut self.log,
                        &mut self.session,
                        token,
                        verified,
                        finish_reason,
                        &self.dispatcher,
                    )
                    .map_err(|error| match error {
                        SessionError::Model(ModelError::Cancelled) => RuntimeError::Cancelled,
                        SessionError::Persistence(error) => RuntimeError::Persistence(error),
                        error => RuntimeError::Session(error),
                    })?
                };
                if let Some(goal) = completed_goal {
                    if let Some(check) = &goal.verification
                        && !check.sources.is_empty()
                    {
                        // Preserve the verified worker report even for an empty or
                        // abbreviated final Stop. The coordinator records this result.
                        if let Some(text) = &result
                            && !text.trim().is_empty()
                            && !text.contains(&check.evidence)
                        {
                            result = Some(format!("{}\n\n{text}", check.evidence));
                        } else if result.as_ref().is_none_or(|text| text.trim().is_empty()) {
                            result = Some(check.evidence.clone());
                        }
                    }
                    view.update_goal(goal);
                    agentor_diagnostics::info!(
                        event = "completion_gate",
                        decision = "verified_complete"
                    );
                }
                if let Some(prepared) = self
                    .execution
                    .reconfigure
                    .as_mut()
                    .and_then(|pending| pending.applied.take())
                {
                    let PreparedModel {
                        provider,
                        dispatcher,
                        history,
                        ..
                    } = prepared;
                    self.provider = provider;
                    let previous = std::mem::replace(&mut self.dispatcher, dispatcher);
                    self.dispatcher.adopt_proposals(&previous);
                    self.history = history;
                    self.dispatcher.sampling =
                        Some((self.provider.clone(), self.session.model().to_owned()));
                }
                self.sync_mode()?;
                self.pending = None;
                if let Some(trigger) = yielded {
                    let guard = self.tasks.lock().map_err(|_| RuntimeError::Closed)?;
                    let tasks = guard.as_ref().ok_or(RuntimeError::Closed)?;
                    wakes.arm(
                        trigger,
                        (view, tasks),
                        &self.session,
                        self.execution.assignment_attached(),
                        token,
                    );
                }
                view.publish(CommandChange::Ended, |snapshot| {
                    snapshot.phase = SessionPhase::Idle;
                    snapshot.active_tool = None;
                });
                Ok(completed(result, finish_reason))
            }
            TurnOutcome::NeedsInput {
                call_id: question_call,
                question,
            } => {
                check_cancellation(token).map_err(|_| RuntimeError::Cancelled)?;
                let checkpoint = self.log.ask(
                    question_call,
                    question,
                    self.execution.assignment_attached(),
                    self.dispatcher.skill_activation(),
                )?;
                let question = checkpoint.question.clone();
                self.pending = Some(checkpoint);
                view.publish(CommandChange::Ended, |snapshot| {
                    snapshot.phase = SessionPhase::WaitingForAnswer(question.clone());
                    snapshot.active_tool = None;
                });
                Ok(CommandResult::WaitingForAnswer(question))
            }
        }
    }
}

#[derive(Clone)]
struct View {
    wakes: wakeup::WakeRegistry,
    supervisor: crate::supervisor::Supervisor,
    input: crate::PendingInput,
    command_id: Option<CommandId>,
    snapshot: watch::Sender<SessionState>,
    context: watch::Sender<Option<ContextReport>>,
    goal: watch::Sender<Option<GoalSnapshot>>,
    /// Лента для состояний задач (`tasks_saved`). Очередь живёт в
    /// RegisteredSession, потому что reserve не держит View общего.
    timeline: TurnTimeline,
}

/// How a published change moves the command it belongs to.
#[derive(Clone, Copy, PartialEq, Eq)]
enum CommandChange {
    Queued,
    Started,
    Ended,
}

impl View {
    fn new(state: SessionState, goal: Option<GoalSnapshot>, timeline: TurnTimeline) -> Self {
        Self {
            wakes: Default::default(),
            supervisor: Default::default(),
            snapshot: watch::channel(state).0,
            context: watch::channel(None).0,
            goal: watch::channel(goal).0,
            command_id: None,
            input: crate::PendingInput::default(),
            timeline,
        }
    }

    fn update_goal(&self, goal: GoalSnapshot) {
        self.goal.send_replace(Some(goal));
    }

    fn for_command(&self, id: CommandId) -> Self {
        Self {
            command_id: Some(id),
            ..self.clone()
        }
    }

    fn publish(&self, change: CommandChange, update: impl FnOnce(&mut SessionState)) {
        self.update(|state| {
            update(state);
            if change != CommandChange::Queued {
                state.activity = None;
            }
            let Some(id) = self.command_id else {
                return;
            };
            state.queued_commands.retain(|item| *item != id);
            match change {
                CommandChange::Queued => state.queued_commands.push(id),
                CommandChange::Started => state.active_command = Some(id),
                CommandChange::Ended if state.active_command == Some(id) => {
                    state.active_command = None;
                }
                CommandChange::Ended => {}
            }
        });
    }

    fn update(&self, update: impl FnOnce(&mut SessionState)) {
        self.update_if(|state| {
            update(state);
            true
        });
    }

    /// Publishes the state if `update` changed it. Subscribers tell states
    /// apart by their revision.
    fn update_if(&self, update: impl FnOnce(&mut SessionState) -> bool) {
        self.snapshot.send_if_modified(|state| {
            let changed = update(state);
            state.revision += u64::from(changed);
            changed
        });
    }

    fn observe(&self, activity: Activity<'_>) {
        self.update_if(|state| {
            let (tool, now) = match activity {
                Activity::Advanced => (state.active_tool.clone(), None),
                Activity::Compacting => (state.active_tool.clone(), Some(TurnActivity::Compacting)),
                Activity::McpProgress(message) => (
                    state.active_tool.clone(),
                    Some(TurnActivity::McpProgress {
                        message: message.to_owned(),
                    }),
                ),
                Activity::ToolStarted(call) => (
                    Some(ActiveTool {
                        id: call.id.clone(),
                        name: call.name.clone(),
                    }),
                    None,
                ),
                Activity::ToolFinished => (None, None),
            };
            let changed = state.active_tool != tool || state.activity != now;
            state.active_tool = tool;
            state.activity = now;
            changed
        });
    }
}

fn persistence(error: impl std::fmt::Display) -> RuntimeError {
    RuntimeError::Persistence(error.to_string())
}

#[cfg(test)]
#[path = "runtime_tests.rs"]
mod tests;
