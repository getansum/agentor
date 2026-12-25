//! The team's host in this runtime: it opens worker sessions in the runtime's
//! registry, prepares their setup from the bootstrap, and exposes an open
//! session as a [`WorkerSession`]. Nothing here calls into the team's board.

use std::{
    future::Future,
    path::{Path, PathBuf},
    pin::Pin,
    sync::{Arc, OnceLock, Weak},
};

use agentor_core::PermissionPolicy;
use agentor_protocol::SessionCommand;
use agentor_team::{
    DelegationContext, TeamHost, TeamState, WorkerError, WorkerSelection, WorkerSession,
    WorkerTurn,
    host::{PreparedSetup, PreparedWorker, WorkerRequest},
    work_item::{IsolatedOptions, IsolatedRun, IsolatedRunError},
};
use futures_util::FutureExt;
use tokio::sync::broadcast;

use crate::{
    BootstrapOptions, Runtime, RuntimeError, SessionHandle, SessionOptions,
    agents::AgentError,
    bootstrap::{Setup, bootstrap, bootstrap_configured},
    instructions::WorkspaceInstructions,
    isolated,
    tools::read_only_policy,
};

/// [`TeamHost`] of one [`Runtime`]. The runtime creates its [`TeamState`] first
/// and binds the host to it afterwards, so the host never owns the team.
#[derive(Default, Clone)]
pub struct RuntimeTeamHost {
    team: Arc<OnceLock<Weak<TeamState>>>,
    /// The runtime's environment slot, shared by handle: a worker opened after
    /// the runtime bound its environment sees the same connection.
    environment: Arc<OnceLock<SharedEnvironmentSlot>>,
}

/// The runtime's environment slot, shared by handle between the runtime and
/// its team host: a worker opened after the runtime bound its environment sees
/// the same connection.
pub(crate) type SharedEnvironmentSlot = Arc<OnceLock<crate::runtime::SharedEnvironment>>;

impl RuntimeTeamHost {
    pub(crate) fn bind(&self, team: &Arc<TeamState>, environment: SharedEnvironmentSlot) {
        let _ = self.team.set(Arc::downgrade(team));
        let _ = self.environment.set(environment);
    }

    fn state(&self) -> Result<Arc<TeamState>, RuntimeError> {
        self.team
            .get()
            .and_then(Weak::upgrade)
            .ok_or(RuntimeError::Closed)
    }

    /// The runtime whose registry a worker session joins: a fresh registry that
    /// shares the owner's team, so an agent never retains its owning map.
    /// Like the team it belongs to, a worker gets its own empty team state that
    /// only shares the usage meter, so it never observes its owner's workers.
    fn registry(&self) -> Result<Runtime, RuntimeError> {
        let owner = self.state()?;
        let mut registry = Runtime::default();
        registry.coordination = Arc::new(agentor_team::TeamState::fork(
            Arc::new(self.clone()),
            &owner,
        ));
        registry.team_host = self.clone();
        // Workers share the owner's environment connection: the worker's tape
        // and the owner's operation records live in the same store.
        if let Some(slot) = self.environment.get().cloned() {
            registry.bind_shared_environment_slot(slot);
        }
        Ok(registry)
    }
}

pub(crate) fn worker_error(error: &RuntimeError) -> WorkerError {
    match error {
        RuntimeError::Cancelled => WorkerError::Cancelled,
        RuntimeError::Closed => WorkerError::Closed,
        RuntimeError::Busy => WorkerError::Busy,
        RuntimeError::ReopenRequired => WorkerError::ReopenRequired,
        RuntimeError::NoExecutor => WorkerError::NoExecutor,
        RuntimeError::Persistence(message) => WorkerError::Persistence(message.clone()),
        RuntimeError::Skill(message) => WorkerError::Skill(message.clone()),
        other => WorkerError::Other(other.to_string()),
    }
}

impl TeamHost for RuntimeTeamHost {
    fn open_worker(
        &self,
        request: WorkerRequest<'_>,
    ) -> Result<Arc<dyn WorkerSession>, AgentError> {
        let registry = self.registry().map_err(agent_error)?;
        let WorkerRequest {
            team,
            member,
            mailbox,
            session_id,
            bootstrap,
            reopen,
        } = request;
        let session_key = session_id.as_str().to_owned();
        let directory = bootstrap.directory;
        let options = SessionOptions {
            bootstrap: BootstrapOptions {
                directory,
                home: bootstrap.home,
                config_path: bootstrap.config_path,
                profile: bootstrap.profile,
                policy: bootstrap.policy,
                environment: bootstrap.environment.clone(),
            },
            id: session_id,
            journal_path: None,
            history: None,
            environment: bootstrap
                .shared_environment()
                .map(crate::runtime::TapeSource::Shared),
        };
        let session_id_ref = session_key;
        let tape = options
            .environment
            .as_ref()
            .and_then(|source| match source {
                crate::runtime::TapeSource::Shared(store) => {
                    agentor_storage::ConversationId::new(session_id_ref)
                        .ok()
                        .and_then(|conversation| {
                            crate::runtime::timeline::TurnTimeline::attach_shared(
                                store.clone(),
                                conversation,
                            )
                            .ok()
                        })
                }
                crate::runtime::TapeSource::Root(_) => None,
            });
        let handle = if let Some(identity) = &member.identity_id {
            // An explicit member identity opens its own persistent project-local
            // memory, independently of the profile, instance ID and journal.
            open_named(
                &registry,
                options,
                mailbox,
                team,
                member.clone(),
                identity.clone(),
                tape,
            )?
        } else {
            registry
                .open_session_with_mailbox(options, mailbox, move || {
                    if reopen {
                        team.admit_member(member.clone())
                    } else {
                        team.add_member(member)
                    }
                })
                .map_err(agent_error)?
        };
        Ok(Arc::new(Worker(handle)))
    }

    fn open_prepared(
        &self,
        worker: PreparedWorker<'_>,
    ) -> Result<Arc<dyn WorkerSession>, AgentError> {
        let registry = self.registry().map_err(agent_error)?;
        let PreparedWorker {
            team,
            member,
            mailbox,
            session_id,
            setup,
            policy,
            coding_project,
            environment,
        } = worker;
        let tape = environment.and_then(|shared| {
            agentor_storage::ConversationId::new(session_id.as_str())
                .ok()
                .and_then(|conversation| {
                    crate::runtime::timeline::TurnTimeline::attach_shared(shared, conversation).ok()
                })
        });
        let setup: Setup = setup
            .downcast()
            .map_err(|_| AgentError::Runtime(WorkerError::Other("foreign worker setup".into())))?;
        let mut dispatcher =
            super::runtime::session_dispatcher(&setup.workspace, policy, setup.editing);
        if let Some(project) = coding_project {
            dispatcher = dispatcher.for_coding_worker(project);
        }
        let handle = registry
            .register_prepared(
                setup,
                dispatcher,
                session_id,
                (None, None, None, tape),
                Some(mailbox),
                move || {
                    team.admit_member(member.clone())
                        .map_err(|error| RuntimeError::Persistence(error.to_string()))
                },
            )
            .map_err(agent_error)?;
        Ok(Arc::new(Worker(handle)))
    }

    fn read_only_policy(&self) -> PermissionPolicy {
        read_only_policy()
    }

    fn run_isolated<'a>(
        &'a self,
        options: IsolatedOptions<'a>,
        cancellation: &'a agentor_model::CancellationToken,
    ) -> Pin<Box<dyn Future<Output = Result<IsolatedRun, IsolatedRunError>> + Send + 'a>> {
        isolated::run_isolated(options, cancellation).boxed()
    }
}

fn agent_error(error: RuntimeError) -> AgentError {
    AgentError::Runtime(worker_error(&error))
}

/// The delegation settings of a session whose dispatcher delegates manually
/// (explicit home/config paths) — automatic delegation wraps these.
pub(crate) struct RuntimeDelegation {
    pub project_journal: bool,
    pub config: Arc<agentor_config::Config>,
    pub instructions: Arc<WorkspaceInstructions>,
    pub model: String,
    pub profile: Option<String>,
}

impl agentor_team::host::DelegationSettings for RuntimeDelegation {
    fn default_selection(&self) -> WorkerSelection {
        WorkerSelection {
            profile: self.profile.clone(),
            model: self.model.clone(),
        }
    }

    fn profile(&self, name: &str) -> Option<WorkerSelection> {
        let profile = self.config.agent_profile(name)?;
        let model = profile.model().map_or_else(
            || self.model.clone(),
            |model| format!("{}/{}", model.provider_name, model.alias),
        );
        Some(WorkerSelection {
            profile: Some(name.into()),
            model,
        })
    }

    fn profiles(&self) -> Vec<String> {
        self.config
            .agent_profiles()
            .map(|(name, _)| name.to_owned())
            .collect()
    }

    fn knows_model(&self, model: &str) -> bool {
        self.config.model(model).is_some()
    }

    fn project_journal(&self) -> bool {
        self.project_journal
    }

    fn instructions_home(&self) -> Option<PathBuf> {
        self.instructions.home().map(|path| path.to_path_buf())
    }

    fn prepare_setup(
        &self,
        directory: &Path,
        profile: Option<&str>,
        policy: PermissionPolicy,
        model: &str,
    ) -> Result<PreparedSetup, WorkerError> {
        bootstrap_configured(
            directory,
            &self.config,
            profile,
            policy,
            Some(model),
            &self.instructions,
        )
        .map(PreparedSetup::new)
        .map_err(|error| WorkerError::Other(error.to_string()))
    }
}

/// An open runtime session as the team sees it.
pub(crate) struct Worker(pub(crate) SessionHandle);

use agentor_protocol::SessionSnapshot;
impl WorkerSession for Worker {
    /// Лента воркера в среде: те же store/conversation, что и у сессии.
    fn tape(&self) -> Option<agentor_team::SessionTape> {
        let (store, conversation) = self.0.tape_shared()?;
        Some(agentor_team::SessionTape::new(store, conversation))
    }

    fn steer(
        &self,
        text: String,
        images: Vec<agentor_protocol::ImageRef>,
    ) -> Result<(), WorkerError> {
        self.0
            .steer(text, images)
            .map_err(|error| worker_error(&error))
    }

    fn queued_input(&self) -> (bool, Vec<agentor_team::PendingMessage>) {
        self.0.queued_input()
    }

    fn take_queued_input(&self) -> Result<Option<agentor_team::PendingMessage>, WorkerError> {
        self.0
            .take_queued_input()
            .map_err(|error| worker_error(&error))
    }

    fn edit_queued_input(&self, id: u64, text: String) -> Result<bool, WorkerError> {
        self.0
            .edit_queued_input(id, text)
            .map_err(|error| worker_error(&error))
    }

    fn remove_queued_input(&self, id: u64) -> Result<bool, WorkerError> {
        self.0
            .remove_queued_input(id)
            .map_err(|error| worker_error(&error))
    }

    fn pause_queued_input(&self, paused: bool) -> Result<(), WorkerError> {
        self.0.pending_input().pause(paused);
        Ok(())
    }
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
    fn instance_id(&self) -> agentor_protocol::SessionInstanceId {
        self.0.instance_id()
    }
    fn phase(&self) -> agentor_protocol::SessionPhase {
        self.0.phase()
    }
    fn snapshot(&self) -> agentor_protocol::SessionSnapshot {
        self.0.snapshot()
    }
    fn subscribe(&self) -> broadcast::Receiver<agentor_protocol::SessionEvent> {
        self.0.subscribe()
    }
    fn watch_worker(&self) -> tokio::sync::watch::Receiver<agentor_protocol::SessionSnapshot> {
        self.0.watch_worker()
    }
    fn worker_snapshot(&self) -> (SessionSnapshot, agentor_team::WorkerActivity) {
        let ((snapshot, activity), _queue) = self.0.worker_snapshot();
        (snapshot, activity)
    }

    fn context_status(
        &self,
    ) -> Result<(Option<u64>, Option<agentor_core::ContextReport>), WorkerError> {
        self.0
            .context_status()
            .map_err(|error| worker_error(&error))
    }
    fn subscribe_context(
        &self,
    ) -> tokio::sync::watch::Receiver<Option<agentor_core::ContextReport>> {
        self.0.subscribe_context()
    }
    fn process_label(&self, id: agentor_protocol::TaskIdentity) -> Option<String> {
        self.0.process_label(id)
    }
    fn live_tool_output(&self) -> Vec<(String, [String; 2])> {
        self.0.live_tool_output()
    }
    fn agent_name(&self) -> Option<String> {
        self.0.agent_name()
    }
    fn supervisor(&self) -> crate::supervisor::Supervisor {
        self.0.supervisor()
    }
    fn local_operations(&self) -> Vec<crate::OperationSnapshot> {
        self.0.local_operations()
    }
    fn start(&self, input: SessionCommand) -> Result<WorkerTurn, WorkerError> {
        let turn = self
            .0
            .try_submit(input)
            .map_err(|error| worker_error(&error))?;
        let command = turn.id();
        let done = async move { turn.wait().await.map_err(|error| worker_error(&error)) };
        Ok(WorkerTurn::new(command, Box::pin(done)))
    }
    fn start_pending(&self, id: u64) -> Result<WorkerTurn, WorkerError> {
        let turn = self
            .0
            .try_submit_pending(id)
            .map_err(|error| worker_error(&error))?;
        let command = turn.id();
        let done = async move { turn.wait().await.map_err(|error| worker_error(&error)) };
        Ok(WorkerTurn::new(command, Box::pin(done)))
    }
    fn cancel_command(&self, id: agentor_protocol::CommandId) {
        self.0.cancel_command(id);
    }
    fn set_permission_mode(&self, mode: crate::PermissionMode) -> Result<(), WorkerError> {
        self.0
            .set_permission_mode(mode)
            .map_err(|error| worker_error(&error))
    }
    fn permission_policy(&self) -> Result<PermissionPolicy, WorkerError> {
        self.0
            .permission_policy()
            .map_err(|error| worker_error(&error))
    }
    fn close(&self) -> Result<(), WorkerError> {
        match self.0.runtime().close_session(&self.0) {
            Ok(()) | Err(RuntimeError::Closed) => Ok(()),
            Err(error) => Err(worker_error(&error)),
        }
    }
    fn delegation(&self) -> Result<Option<DelegationContext>, WorkerError> {
        self.0
            .delegation_context()
            .map_err(|error| worker_error(&error))
    }
}

/// The runtime's typed handles of a coordination view's open workers.
pub(crate) fn worker_handles(coordination: &agentor_team::Coordination) -> Vec<SessionHandle> {
    coordination
        .worker_sessions()
        .into_iter()
        .filter_map(|worker| {
            worker
                .as_any()
                .downcast_ref::<Worker>()
                .map(|worker| worker.0.clone())
        })
        .collect()
}

fn open_named(
    registry: &Runtime,
    options: SessionOptions<'_>,
    mailbox: agentor_team::agents::AgentMailbox,
    team: std::sync::Arc<agentor_agents::Team>,
    member: agentor_agents::Member,
    identity: agentor_team::agents::AgentIdentityId,
    tape: Option<crate::runtime::timeline::TurnTimeline>,
) -> Result<SessionHandle, AgentError> {
    let policy = options.bootstrap.policy;
    let directory = options.bootstrap.directory;
    let mut setup = bootstrap(options.bootstrap).map_err(|error| agent_error(error.into()))?;
    let mut dispatcher =
        super::runtime::session_dispatcher(&setup.workspace, policy, setup.editing);
    let scope = named_memory_scope(&setup.root, &identity)?;
    let database = crate::project_data::prepare_project_memory_database(&setup.root)
        .map_err(|error| agent_error(RuntimeError::Persistence(error.to_string())))?;
    let memory = crate::memory::LocalMemory::open(database, scope)?;
    dispatcher
        .attach_memory(&mut setup.session, memory.clone())
        .map_err(|error| agent_error(error.into()))?;
    crate::project_memory::attach(
        &mut setup.session,
        setup.root.as_path().to_owned(),
        Some(memory),
    );
    let journal = options.journal_path.map(|path| directory.join(path));
    registry
        .register_prepared(
            setup,
            dispatcher,
            options.id,
            (journal, options.history, None, tape),
            Some(mailbox),
            || {
                team.admit_member(member)
                    .map_err(|error| RuntimeError::Persistence(error.to_string()))
            },
        )
        .map_err(agent_error)
}

/// Memory scope of a named agent inside a project. Copies of the database in
/// another workspace must not expose this scope.
fn named_memory_scope(
    root: &crate::WorkspaceRoot,
    identity: &agentor_team::agents::AgentIdentityId,
) -> Result<crate::memory::MemoryScope, AgentError> {
    if identity.0.trim().is_empty() {
        return Err(AgentError::EmptyIdentityId);
    }
    let project = blake3::hash(root.as_path().as_os_str().as_encoded_bytes());
    Ok(crate::memory::MemoryScope::Agent {
        project: crate::memory::ScopeId::new(project.to_hex().as_str())?,
        agent: crate::memory::ScopeId::new(&identity.0)?,
    })
}
