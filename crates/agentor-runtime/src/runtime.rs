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
    admission: Option<i64>,
    handoff: Option<u64>,
    mode: Option<QueuedMode>,
    suspend: Option<&'a std::sync::atomic::AtomicBool>,
    reconfigure: &'a Arc<Mutex<Option<PreparedModel>>>,
    /// Лента хода для записей этой попытки.
    tape: Option<&'a mut TurnRecorder>,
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
}

use agentor_core::{CompactionClearOutcome, ContextReport, Session, SessionError, TurnOutcome};
use agentor_model::{ModelError, ModelProvider};
use tokio::{
    runtime::Handle,
    sync::{broadcast, watch},
};

pub use agentor_core::{DeletionPolicy, PermissionMode, PermissionPolicy, WorkspaceTrust};
use agentor_diagnostics::Instrument;
pub use agentor_model::CancellationToken;
use agentor_protocol::Payload as WirePayload;
use agentor_protocol::{
    ActiveTool, AnswerQuestion, CommandCancelled, CommandDispatched, CommandEdited, CommandQueued,
    CommandRemoved, Progress, QueuePayload, SessionEvent, SessionEventKind, SessionPhase,
    SessionSnapshot,
};
pub use agentor_storage::SessionId;
use agentor_storage::{ConversationId, EnvironmentStore};
use agentor_tools::Workspace;

mod model_switch;
mod queue;
mod recovery;
pub(crate) mod timeline;
pub(crate) use crate::journal::RecoveryMarker;

mod task_updates;
#[cfg(test)]
#[path = "runtime/timeline_tests.rs"]
mod timeline_tests;
mod usage;
mod wakeup;
pub use agentor_protocol::{
    CommandId, CommandResult, QueryResult, SessionCommand, SessionInstanceId, SessionQuery,
    SessionUpdate,
};
pub use agentor_team::{WorkerActivity, WorkerTool};
use queue::Queue;
pub use queue::{RunningTurn, SessionSubscription};
pub use timeline::TimelineSubscription;
use wakeup::TurnCommand;

use crate::tools::Editing;
use crate::{
    BootstrapOptions, SetupError,
    agents::AgentMailbox,
    background::{PromptTaskHandle, WorkflowTaskHandle},
    bootstrap,
    compaction::{self, CompactionTaskHandle},
    execution::{
        Checkpoints, ContinueError, Execution, FinishError, abort_and_save, check_cancellation,
        checkpoint_question, completed, record_answer,
    },
    file_history::FileHistory,
    goal::{self, GoalSnapshot, GoalTransition, GoalUpdateError},
    journal::{
        ExternalActionKind, ExternalActionStatus, ExternalActions, Journal, QuestionCheckpoint,
    },
    tasks::{CancelOutcome, TaskKey, TaskOwner, TaskService, TaskSummary, TaskType},
    tools::{self, Dispatcher, ToolHostError},
};
use timeline::{TurnRecorder, TurnTimeline};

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
        }
    }
}

/// Shared environment connection: the same store the team's tape uses.
pub(crate) type SharedEnvironment = Arc<std::sync::Mutex<EnvironmentStore>>;

type Registry = HashMap<(PathBuf, SessionId), RegisteredSession>;

impl Runtime {
    /// A view of this runtime's team, without a journal or an owner session.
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

    /// The tape of a conversation in the shared environment, creating the
    /// conversation record if it does not exist yet. `None` when this runtime
    /// has no environment bound.
    pub fn owner_tape(&self, id: &SessionId) -> Option<agentor_team::SessionTape> {
        let environment = self.environment()?;
        ensure_conversation(&environment, id);
        let conversation = ConversationId::new(id.as_str()).ok()?;
        Some(agentor_team::SessionTape::new(environment, conversation))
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
}

impl WeakRuntime {
    pub(crate) fn upgrade(&self) -> Option<Runtime> {
        Some(Runtime {
            sessions: self.sessions.upgrade()?,
            coordination: self.coordination.upgrade()?,
            team_host: self.team_host.clone(),
            permissions: self.permissions.clone(),
            environment: Arc::clone(&self.environment),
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
    #[error("Workspace explicitly marked untrusted. Review the stored decision and restart.")]
    UntrustedWorkspace,
    #[error("session is waiting for an answer")]
    WaitingForAnswer,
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

/// A dispatcher bound to this runtime's host services: the `session_goal`
/// tool and MCP discovery. Every session dispatcher in the runtime is built
/// here, so no session loses the goal tool. The caller installs the catalog
/// on its session (`register_prepared`, `run_once`).
pub(crate) fn session_dispatcher(
    workspace: &Workspace,
    policy: PermissionPolicy,
    editing: Editing,
) -> Dispatcher {
    use crate::tools_host::{GoalToolHost, McpConfigHost};
    Dispatcher::new(workspace, policy)
        .with_editing(editing)
        .with_goal_tool(Arc::new(GoalToolHost))
        .with_mcp_config(Arc::new(McpConfigHost))
}

/// Session configuration. Omit `journal_path` for an in-memory session.
/// Provide `environment` to enable the session event tape in the Agentor
/// Environment store; omitted tape means observations are not recorded.
pub struct SessionOptions<'a> {
    pub bootstrap: BootstrapOptions<'a>,
    pub id: SessionId,
    pub journal_path: Option<PathBuf>,
    pub history: Option<FileHistory>,
    /// Лента сессии: своя среда или разделяемое хранилище (воркер команды).
    pub environment: Option<TapeSource>,
}

/// Где живёт лента сессии.
#[derive(Clone)]
pub enum TapeSource {
    /// Среда по пути (владелец сессии; создание — явное).
    Root(agentor_storage::EnvironmentRoot),
    /// Разделяемое хранилище уже открытой среды; диалог = id сессии.
    Shared(Arc<std::sync::Mutex<agentor_storage::EnvironmentStore>>),
}

impl Runtime {
    pub(crate) fn downgrade(&self) -> WeakRuntime {
        WeakRuntime {
            sessions: Arc::downgrade(&self.sessions),
            coordination: self.coordination.weak(),
            team_host: self.team_host.clone(),
            permissions: self.permissions.clone(),
            environment: Arc::clone(&self.environment),
        }
    }

    /// The shared environment connection of this runtime, if one is bound.
    pub fn environment(&self) -> Option<SharedEnvironment> {
        self.environment.get().cloned()
    }

    /// Binds an already opened environment when this runtime has none.
    pub fn bind_environment(&self, store: EnvironmentStore) -> bool {
        self.environment
            .set(Arc::new(std::sync::Mutex::new(store)))
            .is_ok()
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
        }
    }

    pub(crate) fn conversation_scope(&self) -> Self {
        Self {
            permissions: self.permissions.clone(),
            environment: Arc::clone(&self.environment),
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
        let directory = options.bootstrap.directory;
        let setup = bootstrap(options.bootstrap).map_err(RuntimeError::from)?;
        let dispatcher = session_dispatcher(&setup.workspace, policy, setup.editing);
        let journal_path = options.journal_path.map(|path| directory.join(path));
        // Лента всегда из общей среды рантайма: отдельной среды у сессии
        // больше нет. Явный `TapeSource` нужен только тестовым фикстурам
        // (`from_parts_with_environment`) и воркерам со своей средой.
        let ready_timeline = match options.environment.as_ref() {
            Some(crate::runtime::TapeSource::Shared(store)) => {
                ensure_conversation(store, &options.id);
                ConversationId::new(options.id.as_str())
                    .ok()
                    .and_then(|conversation| {
                        crate::runtime::timeline::TurnTimeline::attach_shared(
                            store.clone(),
                            conversation,
                        )
                        .ok()
                    })
            }
            Some(crate::runtime::TapeSource::Root(root)) => {
                let env = match root.open().or_else(|_| root.initialize()) {
                    Ok(store) => Arc::new(std::sync::Mutex::new(store)),
                    Err(error) => {
                        agentor_diagnostics::warn!(event = "timeline_disabled", %error);
                        return self.register_prepared(
                            setup,
                            dispatcher,
                            options.id,
                            (journal_path, options.history, None, None),
                            mailbox,
                            register,
                        );
                    }
                };
                ensure_conversation(&env, &options.id);
                ConversationId::new(options.id.as_str())
                    .ok()
                    .and_then(|conversation| {
                        crate::runtime::timeline::TurnTimeline::attach_shared(
                            env.clone(),
                            conversation,
                        )
                        .ok()
                    })
            }
            None => self.environment().and_then(|env| {
                ensure_conversation(&env, &options.id);
                ConversationId::new(options.id.as_str())
                    .ok()
                    .and_then(|conversation| {
                        crate::runtime::timeline::TurnTimeline::attach_shared(env, conversation)
                            .ok()
                    })
            }),
        };
        self.register_prepared(
            setup,
            dispatcher,
            options.id,
            (journal_path, options.history, None, ready_timeline),
            mailbox,
            register,
        )
    }

    pub(crate) fn register_prepared<E: From<RuntimeError>>(
        &self,
        mut setup: crate::Setup,
        mut dispatcher: Dispatcher,
        id: SessionId,
        (journal_path, history, environment, ready_timeline): (
            Option<PathBuf>,
            Option<FileHistory>,
            Option<EnvironmentStore>,
            Option<crate::runtime::timeline::TurnTimeline>,
        ),
        mailbox: Option<AgentMailbox>,
        register: impl FnOnce() -> Result<(), E>,
    ) -> Result<SessionHandle, E> {
        dispatcher.set_skill_home(setup.skill_home);
        let key = (setup.root.as_path().to_path_buf(), id);
        let mut sessions = self.sessions.lock().map_err(|_| RuntimeError::Closed)?;
        if sessions.contains_key(&key) {
            return Err(RuntimeError::AlreadyOpen.into());
        }
        let journal = journal_path
            .map(|path| Journal::open(path, key.1.as_str(), setup.root))
            .transpose()
            .map_err(|error| RuntimeError::Persistence(error.to_string()))?;
        // Лента среды: диалог создаётся при первом открытии этой сессии;
        // существующий диалог подключается повторно. Готовая лента (воркер
        // команды) или явная среда приходят снаружи; иначе берётся общая
        // среда рантайма.
        let explicit = ready_timeline.map(Ok).or_else(|| {
            environment.map(|mut store| {
                let conversation = ConversationId::new(key.1.as_str())
                    .map_err(|error| RuntimeError::Persistence(error.to_string()))?;
                if store
                    .conversation(&conversation)
                    .map_err(|error| RuntimeError::Persistence(error.to_string()))?
                    .is_none()
                {
                    store
                        .create_conversation(
                            conversation.clone(),
                            agentor_storage::ConversationScope::System,
                            None,
                            timeline::TurnTimeline::now_hint(),
                        )
                        .map_err(|error| RuntimeError::Persistence(error.to_string()))?;
                }
                timeline::TurnTimeline::attach(store, conversation.clone())
                    .map_err(|error| RuntimeError::Persistence(error.to_string()))
            })
        });
        let timeline = explicit.or_else(|| {
            let env = self.environment()?;
            ensure_conversation(&env, &key.1);
            let conversation = ConversationId::new(key.1.as_str()).ok()?;
            let result = timeline::TurnTimeline::attach_shared(env, conversation);
            match result {
                Ok(timeline) => Some(Ok(timeline)),
                Err(error) => {
                    agentor_diagnostics::warn!(event = "timeline_disabled", reason = %error);
                    None
                }
            }
        });
        let timeline = match timeline {
            Some(result) => match result {
                Ok(timeline) => Some(timeline),
                Err(error) => {
                    agentor_diagnostics::warn!(
                        event = "timeline_disabled",
                        reason = %error
                    );
                    None
                }
            },
            None => None,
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
            journal,
            history,
            timeline,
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
        if agent_id.is_some() && handle.inner.local_only {
            let mut activity = WorkerActivity::default();
            activity.restored = handle.restored_transcript_with_tools().ok().map(Arc::new);
            *handle
                .inner
                .view
                .worker_activity
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(activity);
        }
        handle.inner.view.snapshot.send_modify(|snapshot| {
            snapshot.session_id = Some(key.1.as_str().to_owned());
            snapshot.agent_id = agent_id;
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
            && (handle.workflow()?.active().is_some()
                || tasks.as_ref().is_some_and(|service| {
                    service.list().iter().any(|task| task.finished_at.is_none())
                }))
        {
            return Err(RuntimeError::Busy.into());
        }
        commit()?;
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
    unresolved_attempts: Arc<[crate::saved_sessions::ExternalAction]>,
    latest_cancelled_turn: bool,
    workflow: Arc<Mutex<crate::workflow::ManualWorkflowRuns>>,
    state: Arc<tokio::sync::Mutex<Option<LiveSession>>>,
    queue: Queue,
    view: View,
    tasks: Arc<Mutex<Option<TaskService>>>,
    task_journal: Option<ExternalActions>,
    reconfigure: Arc<Mutex<Option<PreparedModel>>>,
    span: agentor_diagnostics::Span,
    /// Лента среды для состояний очереди и задач: общая для всех команд,
    /// не зависит от блокировки сессии.
    timeline: Option<TurnTimeline>,
}

/// An explicit process bound to the session's current permission policy.
pub struct SessionLocalCommand {
    command: crate::permissions::PreparedLocalCommand,
    action_kind: crate::process::ExternalActionKind,
    external_actions: Option<crate::journal::ExternalActions>,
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
        let tape = self.inner.timeline.as_ref().map(|timeline| {
            let (store, conversation) = timeline.shared();
            agentor_team::SessionTape::new(store, conversation)
        });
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

    /// Attempts without a committed outcome when the journal was opened. These
    /// are not live tasks, and may still be running in another process.
    pub fn unresolved_attempts_at_open(&self) -> &[crate::saved_sessions::ExternalAction] {
        &self.inner.unresolved_attempts
    }

    /// Whether the most recent recorded foreground turn was cancelled before opening.
    pub fn latest_cancelled_turn_at_open(&self) -> bool {
        self.inner.latest_cancelled_turn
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
    #[cfg(any(test, feature = "test-support"))]
    pub fn from_parts(
        session: Session,
        provider: Arc<dyn ModelProvider>,
        workspace: Workspace,
        policy: PermissionPolicy,
        editing: Editing,
        journal: Option<Journal>,
        history: Option<FileHistory>,
    ) -> Result<Self, RuntimeError> {
        Self::from_parts_with_environment(
            session, provider, workspace, policy, editing, journal, history, None,
        )
    }

    /// [`Self::from_parts`] with a session event tape in the environment.
    #[cfg(any(test, feature = "test-support"))]
    #[allow(clippy::too_many_arguments)]
    pub fn from_parts_with_environment(
        session: Session,
        provider: Arc<dyn ModelProvider>,
        workspace: Workspace,
        policy: PermissionPolicy,
        editing: Editing,
        journal: Option<Journal>,
        history: Option<FileHistory>,
        environment: Option<crate::runtime::TapeSource>,
    ) -> Result<Self, RuntimeError> {
        let mut session = session;
        let dispatcher = session_dispatcher(&workspace, policy, editing);
        dispatcher.install_catalog(&mut session)?;
        let timeline = environment.and_then(|source| match source {
            crate::runtime::TapeSource::Shared(store) => {
                let conversation = agentor_storage::ConversationId::new("fixture").ok()?;
                crate::runtime::timeline::TurnTimeline::attach_shared(store, conversation)
                    .map(Some)
                    .unwrap_or_else(|error| {
                        agentor_diagnostics::warn!(event = "timeline_disabled", reason = %error);
                        None
                    })
            }
            crate::runtime::TapeSource::Root(root) => {
                let mut store = match root.initialize() {
                    Ok(store) => store,
                    Err(error) => {
                        agentor_diagnostics::warn!(event = "timeline_disabled", reason = %error);
                        return None;
                    }
                };
                let conversation = match agentor_storage::ConversationId::new("fixture") {
                    Ok(conversation) => conversation,
                    Err(_) => return None,
                };
                if let Ok(None) = store.conversation(&conversation)
                    && let Err(error) = store.create_conversation(
                        conversation.clone(),
                        agentor_storage::ConversationScope::System,
                        None,
                        TurnTimeline::now_hint(),
                    )
                {
                    agentor_diagnostics::warn!(event = "timeline_disabled", reason = %error);
                    return None;
                }
                TurnTimeline::attach(store, conversation)
                    .map(Some)
                    .unwrap_or_else(|error| {
                        agentor_diagnostics::warn!(event = "timeline_disabled", reason = %error);
                        None
                    })
            }
        });
        Self::restore(
            Arc::new(Runtime::default()),
            session,
            provider,
            workspace,
            dispatcher,
            journal,
            history,
            timeline,
        )
    }

    /// Sets up both sides of model coordination before restoring a journal.
    pub(crate) fn attach_mailbox(
        session: &mut Session,
        dispatcher: &mut Dispatcher,
        mailbox: AgentMailbox,
    ) -> Result<(), RuntimeError> {
        Ok(dispatcher.attach_mailbox(session, mailbox)?)
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn restore(
        runtime: Arc<Runtime>,
        mut session: Session,
        provider: Arc<dyn ModelProvider>,
        workspace: Workspace,
        mut dispatcher: Dispatcher,
        journal: Option<Journal>,
        history: Option<FileHistory>,
        timeline: Option<TurnTimeline>,
    ) -> Result<Self, RuntimeError> {
        if history.is_some() {
            dispatcher.enable_history(&mut session)?;
        }
        let (unresolved_attempts, latest_cancelled_turn) = journal
            .as_ref()
            .map(Journal::recovery_at_open)
            .transpose()
            .map_err(|error| RuntimeError::Persistence(error.to_string()))?
            .unwrap_or_default();
        let timeline = timeline;
        // Восстановление: лента среды — единственный источник при
        // подключённой ленте; журнал снимков читается только когда ленты нет
        // (старые процессы без среды). История, компакция и цель возвращаются
        // в Session из свёртки записей.
        let (checkpoints, pending) = match &timeline {
            Some(timeline) => {
                let pending = restore_session_from_tape(timeline, &mut session)?;
                (Checkpoints::default(), pending)
            }
            None => Checkpoints::restore_owned(journal, &mut session)
                .map_err(|error| RuntimeError::Persistence(error.to_string()))?,
        };
        let (phase, messages) = match &pending {
            Some(checkpoint) => {
                let question = checkpoint.question.clone();
                let phase = if checkpoint.answer.is_some() {
                    SessionPhase::AnswerRecorded(question)
                } else {
                    SessionPhase::WaitingForAnswer(question)
                };
                (
                    phase,
                    session.history_at_question(&checkpoint.tool_call_id)?,
                )
            }
            None => (SessionPhase::Idle, session.history()?),
        };
        static NEXT_INSTANCE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        let mut view = View::new(
            SessionSnapshot {
                instance_id: SessionInstanceId(
                    NEXT_INSTANCE.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
                ),
                session_id: None,
                agent_id: None,
                tasks: Vec::new(),
                active_command: None,
                queued_commands: Vec::new(),
                revision: 0,
                phase,
                messages: dialogue(messages),
                partial_answer: String::new(),
                active_tool: None,
            },
            session.goal().map(agentor_core::Goal::snapshot),
        );
        if let Some(timeline) = &timeline {
            view.attach_timeline(timeline.clone());
        }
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
        session.prepend_turn_context_source(move |_| {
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
        dispatcher.resume_memory(checkpoints.capture_outbox(), &CancellationToken::new());
        // Область операций команды — лента владельца. Без ленты область не
        // создаётся: восстановление воркеров требует записи в ленту.
        let scope = timeline.as_ref().map(|timeline| {
            let (store, conversation) = timeline.shared();
            agentor_team::ExternalActions::new(agentor_team::SessionTape::new(store, conversation))
        });
        if !dispatcher.is_local_only()
            && let Some(scope) = &scope
        {
            let coordination = runtime.coordination();
            coordination.reconcile_workers(scope, dispatcher.policy());
            coordination.collect_worker_checkouts(scope, dispatcher.policy());
        }
        let task_journal = checkpoints.external_actions(&session, None, None);
        let span = agentor_diagnostics::info_span!("runtime_session", workspace = %workspace.root().display(), session_id = agentor_diagnostics::field::Empty);
        let local_only = dispatcher.is_local_only();
        dispatcher.attach_permissions(runtime.permissions.clone());
        let provider: Arc<dyn ModelProvider> = Arc::new(usage::Metered {
            supervisor: view.supervisor.clone(),
            inner: provider,
            totals: runtime.coordination.usage(),
        });
        dispatcher.sampling = Some((provider.clone(), session.model().to_owned()));
        let tasks = Arc::new(Mutex::new(Some(tasks)));
        let state = LiveSession {
            tasks: tasks.clone(),
            session,
            provider: provider.clone(),
            workspace,
            checkpoints,
            pending,
            execution: Execution::default(),
            dispatcher,
            restored: true,
            failed: false,
            history,
            active_reconfigure: None,
        };
        Ok(Self {
            runtime,
            inner: RegisteredSession {
                local_only,
                unresolved_attempts: unresolved_attempts.into(),
                latest_cancelled_turn,
                workflow: Arc::default(),
                state: Arc::new(tokio::sync::Mutex::new(Some(state))),
                queue: Queue::default(),
                view,
                tasks,
                task_journal,
                reconfigure: Arc::default(),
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

    pub fn snapshot(&self) -> SessionSnapshot {
        self.inner.view.snapshot.borrow().clone()
    }

    pub(crate) fn worker_snapshot(
        &self,
    ) -> (
        (SessionSnapshot, WorkerActivity),
        (bool, Vec<crate::PendingMessage>),
    ) {
        self.inner
            .view
            .input
            .snapshot_with(|| self.worker_dialogue())
    }

    fn worker_dialogue(&self) -> (SessionSnapshot, WorkerActivity) {
        let snapshot = self.inner.view.snapshot.borrow();
        let activity = self
            .inner
            .view
            .worker_activity
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        (snapshot.clone(), activity.clone().unwrap_or_default())
    }

    pub(crate) fn watch_worker(&self) -> watch::Receiver<SessionSnapshot> {
        self.inner.view.snapshot.subscribe()
    }

    /// Read the dialogue and editable queue together at a guidance boundary.
    pub fn snapshot_with_pending_input(&self) -> (SessionSnapshot, Vec<crate::PendingMessage>) {
        let (snapshot, (_, pending)) = self.inner.view.input.snapshot_with(|| self.snapshot());
        (snapshot, pending)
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
    /// A mode change or session close cannot race the authorizing policy.
    pub fn prepare_local_command(
        &self,
        command: crate::process::LocalCommand,
    ) -> Result<SessionLocalCommand, RuntimeError> {
        let guard = Arc::clone(&self.inner.state)
            .try_lock_owned()
            .map_err(|_| RuntimeError::Busy)?;
        let state = guard.as_ref().ok_or(RuntimeError::Closed)?;
        if state.failed {
            return Err(RuntimeError::ReopenRequired);
        }
        let action_kind = command.action_kind();
        let external_actions = state.checkpoints.external_actions(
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

    /// Лента сессии после `after_seq`: записи хода из среды. `None`, когда
    /// лента не подключена или ход держит запись сессии (читайте после
    /// завершения хода или через подписку).
    pub fn timeline(
        &self,
        after_seq: agentor_storage::Seq,
    ) -> Option<agentor_storage::SessionTimeline> {
        let timeline = self.inner.timeline.as_ref()?;
        // Прочитать ленту можно и во время хода: соединение отдельное от
        // журнала снимков, writer не блокируется.
        timeline.timeline(after_seq)
    }

    /// Текущее значение состояния из кэша `session_state` (например "queue").
    /// `None`, когда лента не подключена или значение не записано.
    pub fn session_state(&self, state_kind: &str) -> Option<serde_json::Value> {
        self.inner.timeline.as_ref()?.state(state_kind)
    }

    /// Очередь команд из ленты: последняя запись состояния `queue`
    /// (queued/edited/dispatched/removed/cancelled). Читается из кэша
    /// `session_state`, без прокрутки истории. `None` — лента не подключена.
    pub fn queue_state(&self) -> Option<agentor_protocol::QueueState> {
        let value = self.session_state("queue")?;
        serde_json::from_value(value.get("payload")?.clone()).ok()
    }

    /// Задачи сессии из ленты: последний `tasks_saved` из `session_state`.
    pub fn tasks_state(&self) -> Option<Vec<agentor_protocol::TaskProjection>> {
        let value = self.session_state("tasks")?;
        let tasks = value.get("payload")?.get("tasks")?.clone();
        serde_json::from_value(tasks).ok()
    }

    /// Восстанавливает ход открытой сессии из ленты среды: история
    /// с продолжениями, компакция, цель, незакрытый вопрос и состояние
    /// прерванного хода. Возвращает `None`, если лента не подключена.
    ///
    /// Требует простаивающей сессии: восстановление заменяет историю.
    /// Команда, активный ход и конфигурация модели не меняются.
    pub fn restore_from_tape(&self) -> Result<Option<agentor_core::RestoredSession>, RuntimeError> {
        let Some(timeline) = self.inner.timeline.as_ref() else {
            return Ok(None);
        };
        let Some(tl) = timeline.timeline(agentor_storage::Seq(0)) else {
            return Ok(None);
        };
        // Свёртка по проводным записям: те же типы Payload, что при записи.
        let records: Vec<agentor_protocol::Record> = tl
            .records
            .iter()
            .map(wire_record)
            .collect::<Result<_, _>>()
            .map_err(|error| RuntimeError::Persistence(error.to_string()))?;
        let projection = agentor_core::project(&records)
            .map_err(|error| RuntimeError::Persistence(error.to_string()))?;
        let restored = projection.restore();
        let goal: Option<agentor_core::GoalSnapshot> = restored
            .goal
            .clone()
            .map(serde_json::from_value)
            .transpose()
            .map_err(|error| RuntimeError::Persistence(error.to_string()))?;
        self.with_idle(|state| {
            state
                .session
                .restore_history_with(
                    restored.history.messages.clone(),
                    restored.history.continuations.clone(),
                )
                .map_err(RuntimeError::Session)?;
            if let Some(compaction) = &restored.compaction {
                state
                    .session
                    .restore_compaction(compaction.clone())
                    .map_err(RuntimeError::Session)?;
            }
            if let Some(snapshot) = &goal {
                let goal = agentor_core::Goal::from_snapshot(snapshot.clone())
                    .map_err(|error| RuntimeError::Persistence(error.to_string()))?;
                state.session.set_goal(goal);
            }
            Ok(())
        })?;
        Ok(Some(agentor_core::RestoredSession {
            history: restored.history,
            compaction: restored.compaction,
            goal: restored.goal,
            open_question: restored.open_question,
            interrupted: restored.interrupted,
            last_outcome: restored.last_outcome,
        }))
    }

    /// Разделяемая лента сессии для компонентов, работающих с ней напрямую
    /// (команда, диагностика).
    pub(crate) fn tape_shared(
        &self,
    ) -> Option<(
        Arc<std::sync::Mutex<agentor_storage::EnvironmentStore>>,
        agentor_storage::ConversationId,
    )> {
        self.inner
            .timeline
            .as_ref()
            .map(|timeline| timeline.shared())
    }

    /// Разделяемая лента сессии для компонентов, работающих с ней напрямую
    /// (команда, диагностика).
    pub fn owner_tape(&self) -> Option<agentor_team::SessionTape> {
        self.tape_shared()
            .map(|(store, conversation)| agentor_team::SessionTape::new(store, conversation))
    }

    /// Подсказка ходу: при активном ходе — запись в ленту сессии
    /// (`steering_admitted`); исполнение — на следующей границе пакета
    /// инструментов.
    pub fn steer(
        &self,
        text: String,
        images: Vec<agentor_protocol::ImageRef>,
    ) -> Result<(), RuntimeError> {
        let busy = self.snapshot().active_command.is_some();
        if busy {
            if let Some(timeline) = &self.inner.timeline {
                timeline.append(
                    timeline_kind("steering_admitted"),
                    agentor_protocol::Payload::Dialogue(
                        agentor_protocol::DialoguePayload::SteeringAdmitted(
                            agentor_protocol::SteeringAdmitted { text: text.clone() },
                        ),
                    ),
                );
            }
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

    /// Subscribe before reading a snapshot and ignore events at or below its
    /// revision. If the receiver lags, obtain another snapshot.
    pub fn subscribe(&self) -> broadcast::Receiver<SessionEvent> {
        self.inner.view.events.subscribe()
    }

    /// Подписка на ленту среды (универсальный контракт для клиентов):
    /// возвращает начальную порцию записей от `after_seq` и живой канал
    /// уведомлений. Запись беседы фильтруется для клиента: служебные
    /// группы (эффекты, сабагенты, команда) приходят только как
    /// `StateChanged`, содержимое клиент читает через `session_state`.
    ///
    /// `None`, когда лента не подключена (клиент продолжает пользоваться
    /// `subscribe()`/`snapshot()`).
    pub fn subscribe_records(
        &self,
        after_seq: agentor_storage::Seq,
    ) -> Option<agentor_protocol::RecordSubscription> {
        let timeline = self.inner.timeline.as_ref()?;
        let tl = timeline.timeline(after_seq)?;
        let initial: Vec<agentor_protocol::Record> = tl
            .records
            .iter()
            .map(wire_record)
            .collect::<Result<_, _>>()
            .ok()?;
        Some(agentor_protocol::RecordSubscription {
            next_seq: agentor_protocol::RecordSeq(tl.next_seq.0),
            initial,
        })
    }

    /// Живой канал уведомлений ленты после [`Self::subscribe_records`]:
    /// каждое уведомление — сигнал перечитать ленту от `next_seq`.
    /// `None`, когда лента не подключена.
    pub fn record_notifications(&self) -> Option<crate::runtime::timeline::TimelineSubscription> {
        self.inner
            .timeline
            .as_ref()
            .map(|timeline| timeline.subscribe())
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
                .task_journal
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
            if let Some(snapshot) = &installed {
                // Лента: установлена компакция истории.
                self.inner.view.record_compaction_installed(snapshot);
                state.save_change(&self.inner.view, SessionEventKind::CompactionChanged)?;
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
            state.save_change(&self.inner.view, SessionEventKind::CompactionChanged)
        })
    }

    pub fn clear_compaction(&self) -> Result<CompactionClearOutcome, RuntimeError> {
        self.with_idle(|state| {
            let outcome = state.session.clear_compaction();
            if outcome == CompactionClearOutcome::Cleared {
                self.inner.view.record_compaction_cleared();
                state.save_change(&self.inner.view, SessionEventKind::CompactionChanged)?;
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
        state.save_change(&self.inner.view, SessionEventKind::CompactionChanged)
    }

    /// Read committed dialogue and recorded tool activity without dispatching calls.
    /// An active turn may make the committed history unavailable until it yields.
    pub fn restored_transcript(&self) -> Result<crate::RestoredTranscript, RuntimeError> {
        self.restore_transcript(false)
    }

    /// Like `restored_transcript`, with bounded previews for expandable tool rows.
    pub fn restored_transcript_with_tools(
        &self,
    ) -> Result<crate::RestoredTranscript, RuntimeError> {
        self.restore_transcript(true)
    }

    fn restore_transcript(
        &self,
        include_details: bool,
    ) -> Result<crate::RestoredTranscript, RuntimeError> {
        let state = self
            .inner
            .state
            .try_lock()
            .map_err(|_| RuntimeError::Busy)?;
        let state = state.as_ref().ok_or(RuntimeError::Closed)?;
        let history = match &state.pending {
            Some(checkpoint) => state
                .session
                .history_at_question(&checkpoint.tool_call_id)?,
            None => state.session.history()?,
        };
        // Process numbers are reused after a restart. Only associate outcomes
        // with unambiguous, journaled background launches, never by process number.
        let mut outcomes = std::collections::HashMap::new();
        if let Some(journal) = &self.inner.task_journal {
            use crate::journal::{ExternalActionExecution, ExternalActionKind};
            for action in journal
                .actions()
                .map_err(|e| RuntimeError::Persistence(e.to_string()))?
            {
                if matches!(
                    action.kind,
                    ExternalActionKind::Exec | ExternalActionKind::Shell
                ) && action.execution != ExternalActionExecution::Foreground
                    && let Some(id) = action.tool_call_id
                {
                    outcomes
                        .entry(id)
                        .and_modify(|status| *status = None)
                        .or_insert(Some(action.status));
                }
            }
        }
        Ok(crate::restored_transcript::project(
            history,
            &outcomes,
            include_details,
        ))
    }

    /// Reads a bounded page of a recorded tool result without invoking the tool.
    /// Returns `(fragment, next_byte, total_bytes)`; offsets are UTF-8 boundaries.
    pub fn recorded_tool_output(
        &self,
        id: &str,
        offset: usize,
    ) -> Result<Option<(String, usize, usize)>, RuntimeError> {
        let state = self
            .inner
            .state
            .try_lock()
            .map_err(|_| RuntimeError::Busy)?;
        let state = state.as_ref().ok_or(RuntimeError::Closed)?;
        let history = state.session.history()?;
        let Some(agentor_model::Message::Tool(result)) = history.iter().rev().find(|message| {
            matches!(message, agentor_model::Message::Tool(result) if result.tool_call_id == id)
        }) else { return Ok(None); };
        let text = &result.content;
        if !text.is_char_boundary(offset) {
            return Ok(None);
        }
        let mut end = offset.saturating_add(4096).min(text.len());
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        Ok(Some((text[offset..end].to_owned(), end, text.len())))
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

    pub fn permission_policy(&self) -> Result<PermissionPolicy, RuntimeError> {
        let state = self
            .inner
            .state
            .try_lock()
            .map_err(|_| RuntimeError::Busy)?;
        Ok(state
            .as_ref()
            .ok_or(RuntimeError::Closed)?
            .dispatcher
            .policy())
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
                .map_err(RuntimeError::from)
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
        self.with_idle(|state| {
            let previous = state.dispatcher.policy().mode();
            if previous != mode && self.coordination().has_live_coding_worker() {
                return Err(RuntimeError::Busy);
            }
            state
                .dispatcher
                .set_permission_mode(&mut state.session, mode)?;
            if let Err(error) = save() {
                state
                    .dispatcher
                    .set_permission_mode(&mut state.session, previous)?;
                return Err(error);
            }
            Ok(())
        })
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
            .publish(SessionEventKind::TeamCreated, |snapshot| {
                snapshot.agent_id = Some(id)
            });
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
            state.save_change(&self.inner.view, SessionEventKind::GoalChanged)?;
            state.checkpoints.suggest_title(&goal.spec.outcome);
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
            if goal.is_some() {
                state.save_change(&self.inner.view, SessionEventKind::GoalChanged)?;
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
        operation(Self::idle_state(&mut state)?)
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

    /// Drives a turn with a borrowed progress sink. The caller should request
    /// cancellation through `token` and await completion. Dropping the future
    /// during execution requires reopening the session.
    pub async fn execute_turn(
        &self,
        command: SessionCommand,
        token: &CancellationToken,
        progress: impl for<'event> FnMut(Progress<'event>) -> io::Result<()> + Send,
    ) -> Result<CommandResult, RuntimeError> {
        let token = token.child_token();
        let command = TurnCommand::Client(command);
        let (id, receiver) = self.reserve(&command, &token, false)?;
        let mut slot = receiver.await.map_err(|_| RuntimeError::Cancelled)?;
        let state = slot.state()?;
        let view = self.inner.view.for_command(id);
        let mut guard = ScopedTurn {
            state,
            view: &view,
            finished: false,
        };
        let mut tape = self.inner.timeline.as_ref().map(|timeline| {
            let mut recorder = TurnRecorder::new(timeline.clone());
            recorder.turn_started(None, None);
            recorder
        });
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
                    tape: tape.as_mut(),
                },
                progress,
            )
            .instrument(self.inner.span.clone())
            .await;
        guard.finished = true;
        result
    }

    /// Whether the failed command left the dialogue ready for another prompt.
    /// Never automatically replay a failed turn: tools may already have run.
    pub fn can_continue_after(&self, error: &RuntimeError) -> bool {
        matches!(
            error,
            RuntimeError::Cancelled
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
    coordination: agentor_team::Coordination,
    save: SaveMode,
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
            self.view.publish(SessionEventKind::Failed, |snapshot| {
                snapshot.phase = SessionPhase::Failed;
                snapshot.partial_answer.clear();
                snapshot.active_tool = None;
            });
        }
    }
}

/// Kind записи хранилища → вариант protocol для групп хода.
fn protocol_turn_kind(name: &str) -> agentor_protocol::RecordKind {
    use agentor_protocol::RecordKind as K;
    match name {
        "turn_started" => K::TurnStarted,
        "turn_ended" => K::TurnEnded,
        "user_message" => K::UserMessage,
        "steering_admitted" => K::SteeringAdmitted,
        "question_asked" => K::QuestionAsked,
        "question_answered" => K::QuestionAnswered,
        "assistant_text" => K::AssistantText,
        "assistant_reasoning" => K::AssistantReasoning,
        "assistant_message" => K::AssistantMessage,
        "tool_call" => K::ToolCall,
        "tool_result" => K::ToolResult,
        "compaction_installed" => K::CompactionInstalled,
        "compaction_cleared" => K::CompactionCleared,
        "command_edited" => K::CommandEdited,
        "command_removed" => K::CommandRemoved,
        "command_dispatched" => K::CommandDispatched,
        "command_cancelled" => K::CommandCancelled,
        "task_interrupted" => K::TaskInterrupted,
        _ => K::TurnStarted,
    }
}

/// Вид записи ленты из фиксированного каталога protocol.
fn timeline_kind(name: &str) -> agentor_storage::RecordKind {
    agentor_storage::RecordKind::new(name)
        .map_err(|error| panic!("fixed timeline kind {name}: {error}"))
        .unwrap_or_else(|_| unreachable!())
}

/// Создаёт диалог в общей среде, если его ещё нет: одна сессия — один
/// системный диалог под id сессии.
pub(crate) fn ensure_conversation(environment: &SharedEnvironment, id: &SessionId) {
    let Ok(conversation) = ConversationId::new(id.as_str()) else {
        return;
    };
    let Ok(mut store) = environment.lock() else {
        return;
    };
    if store.conversation(&conversation).ok().flatten().is_none()
        && let Err(error) = store.create_conversation(
            conversation,
            agentor_storage::ConversationScope::System,
            None,
            timeline::TurnTimeline::now_hint(),
        )
    {
        agentor_diagnostics::warn!(event = "conversation_create_failed", %error);
    }
}

/// Проводная запись из хранилища: payload разбирается по группе, вид
/// записи не влияет на разбор (группа определяет содержимое).
pub(crate) fn wire_record(
    stored: &agentor_storage::SessionRecord,
) -> Result<agentor_protocol::Record, serde_json::Error> {
    let payload: agentor_protocol::Payload = serde_json::from_value(stored.payload.clone())?;
    // Проводной вид записи определяется payload-группой; kind записи
    // соответствует виду состояния, под которым она была записана
    // (queue/tasks/goal_changed/compaction_*/continuation_used), а группы
    // хода (turn/dialogue/model/tools) хранят kind самой записи.
    // Проводной вид записи определяется payload-группой: состояния
    // (queue/tasks/goal/continuation/compaction) пишутся под видом своего
    // состояния, группы хода несут kind самой записи из хранилища.
    let kind = match stored
        .payload
        .get("group")
        .and_then(serde_json::Value::as_str)
    {
        Some("queue") => agentor_protocol::RecordKind::CommandQueued,
        Some("tasks") => agentor_protocol::RecordKind::TasksSaved,
        Some("goal") => agentor_protocol::RecordKind::GoalChanged,
        Some("context") => agentor_protocol::RecordKind::ContinuationUsed,
        Some("title") => agentor_protocol::RecordKind::TitleChanged,
        // Группы хода: kind записи хранилища snake_case ↔ вариант protocol.
        _ => protocol_turn_kind(stored.kind.as_str()),
    };
    Ok(agentor_protocol::Record {
        session: agentor_protocol::SessionRefWire {
            conversation: String::new(),
            seq: agentor_protocol::RecordSeq(stored.seq.0),
        },
        at_ms: stored.at_ms,
        kind,
        attempt: stored
            .attempt
            .clone()
            .and_then(|a| agentor_protocol::AttemptId::new(a.as_str().to_owned()).ok()),
        parent_attempt: None,
        payload,
    })
}

/// Восстановление сессии из ленты: свёртка записей заменяет payload.
/// История с продолжениями, компакция и цель возвращаются в Session;
/// возвращает незакрытый вопрос (чекпойнт) для активной сессии.
fn restore_session_from_tape(
    timeline: &crate::runtime::timeline::TurnTimeline,
    session: &mut Session,
) -> Result<Option<QuestionCheckpoint>, RuntimeError> {
    let Some(tl) = timeline.timeline(agentor_storage::Seq(0)) else {
        return Ok(None);
    };
    let records: Vec<agentor_protocol::Record> = tl
        .records
        .iter()
        .map(wire_record)
        .collect::<Result<_, _>>()
        .map_err(|error| RuntimeError::Persistence(error.to_string()))?;
    let projection = agentor_core::project(&records)
        .map_err(|error| RuntimeError::Persistence(error.to_string()))?;
    let restored = projection.restore();
    let open_question = restored.open_question.clone();
    let mut messages = restored.history.messages;
    let continuations = restored.history.continuations;
    let pending = open_question.as_ref().map(|question| {
        // call_id вопроса ищется в записи question_asked ленты.
        let call_id = records
            .iter()
            .rev()
            .filter_map(|record| match &record.payload {
                agentor_protocol::Payload::Dialogue(
                    agentor_protocol::DialoguePayload::QuestionAsked(asked),
                ) => Some(asked.call_id.clone()),
                _ => None,
            })
            .next()
            .unwrap_or_default();
        (question.clone(), call_id)
    });
    if let Some((_question, call_id)) = &pending {
        // Обрезаем историю на вопросе: assistant с question-вызовом —
        // граница аборта; результаты пакета после неё не пишутся в ленту.
        let cut = messages
            .iter()
            .rposition(|message| matches!(message, agentor_model::Message::Assistant(_)))
            .map_or(messages.len(), |index| index + 1);
        let cut_messages: Vec<agentor_model::Message> = messages.drain(..cut).collect();
        let cut_continuations: Vec<Option<agentor_model::Continuation>> =
            continuations.into_iter().take(cut_messages.len()).collect();
        session
            .restore_at_question_with(cut_messages, cut_continuations, call_id)
            .map_err(RuntimeError::Session)?;
    } else {
        session
            .restore_history_with(messages, continuations)
            .map_err(RuntimeError::Session)?;
    }
    if let Some(compaction) = &restored.compaction {
        session
            .restore_compaction(compaction.clone())
            .map_err(RuntimeError::Session)?;
    }
    if let Some(goal_value) = &restored.goal {
        let snapshot: agentor_core::GoalSnapshot = serde_json::from_value(goal_value.clone())
            .map_err(|error| RuntimeError::Persistence(error.to_string()))?;
        let goal = agentor_core::Goal::from_snapshot(snapshot)
            .map_err(|error| RuntimeError::Persistence(error.to_string()))?;
        session.set_goal(goal);
    }
    Ok(pending.map(|(question, call_id)| QuestionCheckpoint {
        question,
        tool_call_id: call_id,
        answer: None,
        assignment_attached: None,
        skill_activation: None,
    }))
}

struct LiveSession {
    tasks: Arc<Mutex<Option<TaskService>>>,
    session: Session,
    provider: Arc<dyn ModelProvider>,
    workspace: Workspace,
    checkpoints: Checkpoints<'static>,
    pending: Option<QuestionCheckpoint>,
    execution: Execution,
    dispatcher: Dispatcher,
    restored: bool,
    failed: bool,
    history: Option<FileHistory>,
    active_reconfigure: Option<Arc<Mutex<Option<PreparedModel>>>>,
}

impl LiveSession {
    fn invalidate_goal_evidence(&mut self, view: &View) -> Result<(), RuntimeError> {
        let Some(goal) = self
            .session
            .goal()
            .filter(|goal| goal.has_assignment() && goal.status() == goal::GoalStatus::Active)
        else {
            return Ok(());
        };
        let floor = self
            .checkpoints
            .external_actions(&self.session, None, None)
            .map(|journal| journal.actions())
            .transpose()
            .map_err(|error| RuntimeError::Persistence(error.to_string()))?
            .and_then(|actions| actions.last().map(|action| action.id));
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
            self.session.set_goal(next);
            self.save_change(view, SessionEventKind::GoalChanged)?;
        }
        Ok(())
    }

    fn save_change(&mut self, view: &View, event: SessionEventKind) -> Result<(), RuntimeError> {
        if let Err(error) = self.checkpoints.save(&self.session, None) {
            self.failed = true;
            view.publish(SessionEventKind::Failed, |snapshot| {
                snapshot.phase = SessionPhase::Failed
            });
            return Err(RuntimeError::Persistence(error.to_string()));
        }
        if matches!(event, SessionEventKind::GoalChanged) {
            view.goal
                .send_replace(self.session.goal().map(agentor_core::Goal::snapshot));
        }
        view.publish(event, |_| {});
        Ok(())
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

    async fn run(
        &mut self,
        command: TurnCommand,
        view: &View,
        token: &CancellationToken,
        cancelled: CancelRecovery,
        options: RunOptions<'_>,
        progress: impl for<'event> FnMut(Progress<'event>) -> io::Result<()> + Send,
    ) -> Result<CommandResult, RuntimeError> {
        let RunOptions {
            admission,
            handoff,
            mode,
            reconfigure,
            mut tape,
            ..
        } = options;
        if token.is_cancelled() {
            view.publish(SessionEventKind::Cancelled, |_| {});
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
            self.dispatcher = dispatcher;
            self.history = history;
            self.dispatcher.sampling =
                Some((self.provider.clone(), self.session.model().to_owned()));
        }
        let recover = matches!(command, TurnCommand::Recover);
        let recoverable = recover
            || matches!(
                command,
                TurnCommand::Recoverable(
                    SessionCommand::Send(_)
                        | SessionCommand::SendImages { .. }
                        | SessionCommand::UseSkill { .. }
                )
            );
        let _lease = if recoverable {
            self.checkpoints.recovery_lease()?
        } else {
            None
        };
        if recover && !self.can_resume()? {
            return Err(RuntimeError::NoRecordedAnswer);
        }
        self.dispatcher.settle_mail(&self.session)?;
        let mut actions = self.checkpoints.external_actions(
            &self.session,
            view.snapshot.borrow().agent_id.as_deref(),
            view.command_id,
        );
        let question = self
            .pending
            .as_ref()
            .map(|checkpoint| checkpoint.question.id);
        let attempt = actions
            .as_mut()
            .map(|actions| {
                actions.queued_under(admission);
                self.checkpoints.begin_turn_attempt(actions, question)
            })
            .transpose()
            .map_err(|error| {
                view.publish(SessionEventKind::Failed, |_| {});
                RuntimeError::Persistence(error.to_string())
            })?;
        self.checkpoints.recoverable_attempt = if recoverable {
            attempt.as_ref().map(|a| a.id())
        } else {
            None
        };
        if let Some(command) = view.command_id {
            let instance = view.snapshot.borrow().instance_id;
            self.dispatcher.scope_permissions(instance, command);
        }
        let mut invoked_tool = false;
        let mut progress = progress;
        // Лента хода: записи среды. LiveSession не владеет лентой — она
        // в RegisteredSession (self.inner у SessionHandle). Передаём клон
        // в run через отдельный параметр.
        // A worker can spend hours alternating short tools and short requests.
        // Keep its review clock across those transitions, scoped to this turn.
        let worker = self.dispatcher.is_local_only().then(|| {
            view.supervisor
                .start("worker_turn", None, attempt.as_ref().map(|a| a.id()))
        });
        let mut result = self
            .execute(
                command,
                view,
                token,
                (actions, attempt.as_ref().and_then(|a| a.interrupted())),
                RunOptions {
                    admission,
                    handoff,
                    mode,
                    reconfigure,
                    suspend: options.suspend,
                    tape: tape.as_deref_mut(),
                },
                |event| {
                    if let Some(worker) = &worker {
                        worker.activity();
                    }
                    invoked_tool |= matches!(event, Progress::ToolStarted { .. });
                    progress(event)
                },
            )
            .await;
        self.checkpoints.recoverable_attempt = None;
        let suspended = matches!(result, Err(RuntimeError::Cancelled))
            && options
                .suspend
                .is_some_and(|flag| flag.load(std::sync::atomic::Ordering::Acquire));
        if let Err(error) = &result {
            if suspended && self.checkpoints.recovery_marker().is_some() {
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
                    && self.checkpoints.is_persistent()
                    && !abort_on_cancel
                    && !policy_paused
                {
                    self.failed = true;
                } else {
                    self.pending = None;
                    if let Err(error) = abort_and_save(&mut self.session, &mut self.checkpoints) {
                        self.failed = true;
                        result = Err(RuntimeError::Persistence(error.to_string()));
                    }
                }
            }
            view.publish(
                if matches!(result, Err(RuntimeError::Cancelled)) {
                    SessionEventKind::Cancelled
                } else {
                    SessionEventKind::Failed
                },
                |snapshot| {
                    snapshot.phase = if self.failed {
                        SessionPhase::Failed
                    } else {
                        SessionPhase::Idle
                    };
                    if let Ok(messages) = self.session.history() {
                        snapshot.messages = dialogue(messages);
                    }
                    snapshot.partial_answer.clear();
                    snapshot.active_tool = None;
                },
            );
        }
        if !self.failed && self.dispatcher.settle_mail(&self.session).is_err() {
            // The transcript is already durable. Retry reconciliation at the next
            // admission rather than failing or replaying a committed command.
            agentor_diagnostics::warn!(event = "mail_settlement_deferred");
        }
        if let Some(attempt) = attempt {
            let status = match &result {
                Ok(CommandResult::Completed { .. }) => Some(ExternalActionStatus::Completed),
                Ok(CommandResult::WaitingForAnswer(_)) => Some(ExternalActionStatus::NeedsInput),
                Err(_) if question.is_some() && invoked_tool && self.pending.is_some() => {
                    Some(ExternalActionStatus::EffectsUnconfirmed)
                }
                Err(RuntimeError::Cancelled)
                    if suspended && self.checkpoints.recovery_marker().is_some() =>
                {
                    None
                }
                Err(RuntimeError::Cancelled) => Some(ExternalActionStatus::Cancelled),
                Err(RuntimeError::Persistence(_)) => None,
                Err(_) => Some(ExternalActionStatus::Failed),
            };
            if let Some(status) = status {
                attempt.finish_turn(status);
            }
        }
        // Лента: исход хода и итоговый шаг модели. Прерванный ход
        // (отмена с checkpoint/ошибка записи) остаётся без turn_ended —
        // восстановление различает состояния по незакрытым записям.
        if let Some(tape) = &mut tape {
            if matches!(result, Ok(CommandResult::Completed { .. })) {
                let text = self
                    .session
                    .history()
                    .ok()
                    .and_then(|messages| messages.last())
                    .and_then(|message| match message {
                        agentor_model::Message::Assistant(assistant) => assistant.content.clone(),
                        _ => None,
                    });
                tape.step_completed(text.as_deref(), agentor_model::FinishReason::Stop, None);
            }
            let outcome = match &result {
                Ok(CommandResult::Completed { .. }) => {
                    Some(agentor_protocol::TurnOutcome::Completed)
                }
                Ok(CommandResult::WaitingForAnswer(_)) => {
                    Some(agentor_protocol::TurnOutcome::WaitingForInput)
                }
                Err(RuntimeError::Cancelled)
                    if suspended && self.checkpoints.recovery_marker().is_some() =>
                {
                    None
                }
                Err(RuntimeError::Persistence(_)) => None,
                Err(RuntimeError::Cancelled) => Some(agentor_protocol::TurnOutcome::Cancelled),
                Err(_) => Some(agentor_protocol::TurnOutcome::Failed),
            };
            tape.turn_ended(outcome);
        }
        result
    }

    #[allow(clippy::too_many_arguments)]
    async fn execute(
        &mut self,
        command: TurnCommand,
        view: &View,
        token: &CancellationToken,
        (actions, interrupted): (Option<crate::journal::ExternalActions>, Option<i64>),
        options: RunOptions<'_>,
        mut progress: impl for<'event> FnMut(Progress<'event>) -> io::Result<()> + Send,
    ) -> Result<CommandResult, RuntimeError> {
        let RunOptions {
            handoff,
            mode,
            reconfigure,
            tape,
            ..
        } = options;
        let wakes = &view.wakes;
        let command = match command {
            TurnCommand::Recoverable(command) => TurnCommand::Client(command),
            command => command,
        };
        let mut timeline_slot = tape;
        let timeline_tape = timeline_slot
            .as_ref()
            .map(|recorder| recorder.timeline_handle().clone());
        match command {
            TurnCommand::Recoverable(_) => unreachable!(),
            TurnCommand::Recover => {
                let marker = self
                    .checkpoints
                    .recovery_marker()
                    .ok_or(RuntimeError::NoRecordedAnswer)?;
                self.session.resume_model_request()?;
                self.dispatcher.reset_turn();
                if let Some((id, args)) = marker.skill {
                    let activation = self.dispatcher.prepare_skill(&id, &args)?;
                    self.dispatcher.activate_skill(activation);
                }
                self.execution = Execution::default();
                if marker.assignment {
                    self.execution.resume_wakeup(&self.session);
                }
                self.restored = false;
                self.active_reconfigure = Some(Arc::clone(reconfigure));
                view.publish(SessionEventKind::Started, |snapshot| {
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
                view.publish(SessionEventKind::Started, |snapshot| {
                    snapshot.phase = SessionPhase::Running;
                });
                self.checkpoints
                    .save(&self.session, None)
                    .map_err(|error| RuntimeError::Persistence(error.to_string()))?;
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
                        interrupted,
                    )
                    .map_err(|error| RuntimeError::Persistence(error.to_string()))?;
                    self.session.interrupt_turn()?;
                    self.pending = None;
                }
                if let Some(mode) = mode {
                    let previous = self.dispatcher.policy().mode();
                    if previous != mode.value {
                        if mode.coordination.has_live_coding_worker() {
                            return Err(RuntimeError::Busy);
                        }
                        self.dispatcher
                            .set_permission_mode(&mut self.session, mode.value)?;
                        if let Err(error) = (mode.save)() {
                            self.dispatcher
                                .set_permission_mode(&mut self.session, previous)?;
                            return Err(error);
                        }
                    }
                }
                let prompt = user_dialogue(message.clone(), images.clone());
                if let Some(tape) = timeline_slot.as_deref_mut() {
                    tape.user_message(&message.clone());
                }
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
                    if let Some(tape) = timeline_slot.as_deref_mut() {
                        tape.steering_admitted(&item.text);
                    }
                }
                self.execution = Execution::default();
                self.active_reconfigure = Some(Arc::clone(reconfigure));
                self.execution.reconfigure = Some(PendingReconfigure {
                    shared: Arc::clone(reconfigure),
                    applied: None,
                    external_actions: None,
                });
                self.restored = false;
                view.publish(SessionEventKind::Started, |snapshot| {
                    let messages = Arc::make_mut(&mut snapshot.messages);
                    messages.push(prompt);
                    messages.extend(
                        guidance
                            .iter()
                            .map(|item| user_dialogue(item.text.clone(), item.images.clone())),
                    );
                    snapshot.phase = SessionPhase::Running;
                });
                self.checkpoints
                    .save(&self.session, None)
                    .map_err(|error| RuntimeError::Persistence(error.to_string()))?;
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
                    record_answer(
                        &self.session,
                        &mut self.checkpoints,
                        checkpoint,
                        answer.clone(),
                    )
                    .map_err(|error| RuntimeError::Persistence(error.to_string()))?;
                    if let Some(tape) = &mut timeline_slot {
                        // Ответ завершает попытку вопроса через parent_attempt.
                        tape.question_answered(&answer.answer);
                    }
                }
                crate::execution::recover_question(
                    &mut self.session,
                    checkpoint,
                    self.restored,
                    token,
                    interrupted,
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
                view.publish(SessionEventKind::QuestionAnswered, |snapshot| {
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
                .checkpoints
                .external_actions(&self.session, None, None)
                .map(ExternalActions::without_goal);
        }
        self.execution.yield_allowed = wakes.allowed();
        self.execution.input = view.input.clone();
        self.execution.set_context_observer(view.context.clone());
        let goal_view = view.clone();
        self.execution
            .set_goal_observer(move |goal| goal_view.update_goal(goal));
        let steering_view = view.clone();
        self.execution.set_steering_observer(move |messages| {
            steering_view.publish(SessionEventKind::SteeringAdmitted, |snapshot| {
                snapshot.messages = messages;
                snapshot.partial_answer.clear();
            });
        });
        let outcome = self
            .execution
            .advance(
                &mut self.session,
                self.provider.as_ref(),
                &mut self.dispatcher,
                crate::execution::TurnStorage {
                    history: self.history.as_mut(),
                    checkpoints: Some(&mut self.checkpoints),
                    timeline: timeline_slot,
                },
                token,
                |event| {
                    view.progress(&event);
                    progress(event)
                },
            )
            .await
            .map_err(|error| match error {
                SessionError::Model(ModelError::Cancelled) => RuntimeError::Cancelled,
                SessionError::ToolBatchCheckpoint(error) => RuntimeError::Persistence(error),
                error => RuntimeError::Session(error),
            })?;
        match outcome {
            TurnOutcome::Finished(finish_reason) => {
                let yielded = self.dispatcher.take_yield();
                let verified = self.execution.take_verified_goal();
                let completed_goal = verified.as_ref().map(agentor_core::Goal::snapshot);
                // Yield ends on a tool result, not an assistant answer. Persist the
                // complete batch without final-answer validation or memory capture.
                let mut result = if yielded.is_some() {
                    self.checkpoints
                        .save(&self.session, None)
                        .map(|_| None)
                        .map_err(FinishError::Save)
                } else {
                    self.checkpoints.finish_turn(
                        &mut self.session,
                        token,
                        verified,
                        finish_reason,
                        &self.dispatcher,
                    )
                }
                .map_err(|error| match error {
                    FinishError::Session(SessionError::Model(ModelError::Cancelled)) => {
                        RuntimeError::Cancelled
                    }
                    FinishError::Session(error) => RuntimeError::Session(error),
                    FinishError::Save(error) => RuntimeError::Persistence(error.to_string()),
                })?;
                if let Some(goal) = completed_goal {
                    if let Some(check) = &goal.verification
                        && !check.sources.is_empty()
                    {
                        // Preserve the verified worker report even for an empty or
                        // abbreviated final Stop. The coordinator journals this result.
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
                    self.dispatcher = dispatcher;
                    self.history = history;
                    self.dispatcher.sampling =
                        Some((self.provider.clone(), self.session.model().to_owned()));
                }
                self.pending = None;
                let messages = self.session.history()?;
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
                view.publish(SessionEventKind::Completed, |snapshot| {
                    snapshot.phase = SessionPhase::Idle;
                    snapshot.messages = dialogue(messages);
                    snapshot.partial_answer.clear();
                    snapshot.active_tool = None;
                });
                Ok(completed(result, finish_reason))
            }
            TurnOutcome::NeedsInput {
                call_id: question_call,
                question,
            } => {
                check_cancellation(token).map_err(|_| RuntimeError::Cancelled)?;
                let (checkpoint, _) = checkpoint_question(
                    &self.session,
                    &mut self.checkpoints,
                    question_call,
                    question,
                    self.execution.assignment_attached(),
                    self.dispatcher.skill_activation(),
                )
                .map_err(|error| RuntimeError::Persistence(error.to_string()))?;
                let question = checkpoint.question.clone();
                // Advance уже забрал recorder; вопрос пишется свежим
                // recorder'ом той же ленты — с call_id для восстановления.
                if let Some(tape) = timeline_tape.as_ref() {
                    let mut recorder = TurnRecorder::new(tape.clone());
                    recorder.question_asked(&checkpoint.tool_call_id, &question);
                }
                let messages =
                    dialogue(self.session.history_at_question(&checkpoint.tool_call_id)?);
                self.pending = Some(checkpoint);
                view.publish(
                    SessionEventKind::QuestionAsked(question.clone()),
                    |snapshot| {
                        snapshot.phase = SessionPhase::WaitingForAnswer(question.clone());
                        snapshot.messages = messages;
                        snapshot.partial_answer.clear();
                        snapshot.active_tool = None;
                    },
                );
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
    snapshot: watch::Sender<SessionSnapshot>,
    events: broadcast::Sender<SessionEvent>,
    context: watch::Sender<Option<ContextReport>>,
    goal: watch::Sender<Option<GoalSnapshot>>,
    worker_activity: Arc<Mutex<Option<WorkerActivity>>>,
    /// Лента среды для состояний задач (tasks_saved). Очередь живёт в
    /// RegisteredSession, потому что reserve не держит View общего.
    timeline: Option<TurnTimeline>,
}

impl View {
    fn new(snapshot: SessionSnapshot, goal: Option<GoalSnapshot>) -> Self {
        let (snapshot, _) = watch::channel(snapshot);
        let (events, _) = broadcast::channel(128);
        Self {
            wakes: Default::default(),
            supervisor: Default::default(),
            snapshot,
            events,
            context: watch::channel(None).0,
            goal: watch::channel(goal).0,
            command_id: None,
            input: crate::PendingInput::default(),
            worker_activity: Arc::default(),
            timeline: None,
        }
    }

    /// Подключает ленту после создания View (создание диалога в среде).
    fn attach_timeline(&mut self, timeline: TurnTimeline) {
        self.timeline = Some(timeline);
    }

    fn update_goal(&self, goal: GoalSnapshot) {
        self.goal.send_replace(Some(goal.clone()));
        // Лента: цель сессии — снимок GoalSnapshot сериализуем и
        // валидируется Goal::from_snapshot при восстановлении.
        if let Some(timeline) = &self.timeline {
            let value = serde_json::to_value(&goal).ok();
            if let Some(goal_value) = value {
                timeline.append(
                    timeline_kind("goal_changed"),
                    WirePayload::Goal(agentor_protocol::GoalPayload::Changed(
                        agentor_protocol::GoalChanged { goal: goal_value },
                    )),
                );
            }
        }
        self.publish(SessionEventKind::GoalChanged, |_| {});
    }

    /// Лента: установлена компакция истории.
    pub(crate) fn record_compaction_installed(&self, snapshot: &agentor_core::CompactionSnapshot) {
        if let Some(timeline) = &self.timeline {
            timeline.append(
                timeline_kind("compaction_installed"),
                WirePayload::Context(agentor_protocol::ContextPayload::CompactionInstalled(
                    agentor_protocol::CompactionInstalled {
                        covered_turns: snapshot.covered_turns as u64,
                        summary: (!snapshot.summary.is_empty()).then(|| snapshot.summary.clone()),
                        summary_object: None,
                    },
                )),
            );
        }
    }

    /// Лента: сводка компакции снята.
    pub(crate) fn record_compaction_cleared(&self) {
        if let Some(timeline) = &self.timeline {
            timeline.append(
                timeline_kind("compaction_cleared"),
                WirePayload::Context(agentor_protocol::ContextPayload::CompactionCleared(
                    agentor_protocol::CompactionCleared {},
                )),
            );
        }
    }

    fn for_command(&self, id: CommandId) -> Self {
        Self {
            command_id: Some(id),
            ..self.clone()
        }
    }

    fn publish(&self, kind: SessionEventKind, update: impl FnOnce(&mut SessionSnapshot)) {
        self.publish_if(kind, |snapshot| {
            update(snapshot);
            true
        });
    }

    fn publish_if(
        &self,
        kind: SessionEventKind,
        update: impl FnOnce(&mut SessionSnapshot) -> bool,
    ) {
        self.snapshot.send_if_modified(|snapshot| {
            if !update(snapshot) {
                return false;
            }
            if let Some(activity) = self
                .worker_activity
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .as_mut()
            {
                match kind {
                    SessionEventKind::Completed
                    | SessionEventKind::Cancelled
                    | SessionEventKind::Failed
                    | SessionEventKind::QuestionAsked(_) => {
                        activity.end_turn(snapshot.messages.len())
                    }
                    SessionEventKind::SteeringAdmitted => activity.reset_text(),
                    _ => {}
                }
            }
            snapshot.revision += 1;
            if let Some(id) = self.command_id {
                match kind {
                    SessionEventKind::Queued => snapshot.queued_commands.push(id),
                    SessionEventKind::Started | SessionEventKind::QuestionAnswered => {
                        snapshot.queued_commands.retain(|item| *item != id);
                        snapshot.active_command = Some(id);
                    }
                    SessionEventKind::Completed
                    | SessionEventKind::Cancelled
                    | SessionEventKind::Failed
                    | SessionEventKind::QuestionAsked(_) => {
                        snapshot.queued_commands.retain(|item| *item != id);
                        if snapshot.active_command == Some(id) {
                            snapshot.active_command = None;
                        }
                    }
                    _ => {}
                }
            }
            let _ = self.events.send(SessionEvent {
                instance_id: snapshot.instance_id,
                session_id: snapshot.session_id.clone(),
                agent_id: snapshot.agent_id.clone(),
                command_id: self.command_id,
                revision: snapshot.revision,
                kind,
            });
            true
        });
    }

    fn progress(&self, event: &Progress<'_>) {
        let record = |snapshot: &SessionSnapshot| {
            let mut overlay = self
                .worker_activity
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let Some(activity) = overlay.as_mut() else {
                return false;
            };
            activity.record(*event, snapshot.messages.len());
            true
        };
        match event {
            Progress::TextDelta(text) => {
                self.publish(SessionEventKind::TextDelta((*text).into()), |snapshot| {
                    record(snapshot);
                    snapshot.partial_answer.push_str(text)
                });
            }
            Progress::ToolStarted { id, name, .. } => {
                let tool = ActiveTool {
                    id: (*id).into(),
                    name: (*name).into(),
                };
                self.publish(SessionEventKind::ToolStarted(tool.clone()), |snapshot| {
                    record(snapshot);
                    snapshot.active_tool = Some(tool)
                });
            }
            Progress::ToolFinished { id, ok, .. } => {
                self.publish(
                    SessionEventKind::ToolFinished {
                        id: (*id).into(),
                        ok: *ok,
                    },
                    |snapshot| {
                        record(snapshot);
                        snapshot.active_tool = None;
                    },
                );
            }
            Progress::ModelStepEnded
            | Progress::ToolDetail { .. }
            | Progress::ToolImages { .. } => {
                self.snapshot.send_if_modified(|snapshot| record(snapshot));
            }
            _ => {}
        }
    }
}

pub(crate) use crate::journal::{dialogue, user_dialogue, visible_message};

#[cfg(test)]
#[path = "runtime_tests.rs"]
mod tests;
