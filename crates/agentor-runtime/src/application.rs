//! Configured workspace sessions and persistent workspace preferences.

use std::{
    error::Error,
    path::{Path, PathBuf},
    sync::Arc,
};

use crate::{
    BootstrapOptions, Runtime, RuntimeError, SessionHandle, Workspace, WorkspaceRoot,
    WorkspaceTrust,
    agents::AgentMailbox,
    bootstrap,
    coordination::CoordinationError,
    hooks_check, mcp_check,
    memory::{LocalMemory, MemoryScope},
    runtime::session_dispatcher,
    session_store::SessionCatalog,
};
pub use agentor_config::ConfigError;
pub use agentor_storage::{
    EnvironmentError, EnvironmentRoot, HistoryWorkspaceId, WorkspaceTrustDecision,
};
use agentor_storage::{WorkspaceTrustError, WorkspaceTrustStore};
use agentor_workspace::WorkspaceRootError;
pub use agentor_workspace_change::HistoryOptions;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MemoryOptions {
    pub database: PathBuf,
    pub scope: MemoryScope,
}

/// The stores and tools of a session.
#[derive(Clone, Default)]
pub struct SessionServices {
    /// A session named by the caller, created on first use. It works in the
    /// given directory itself and without the project's local services. Without
    /// a name, the last selected session of the project is used.
    pub session: Option<crate::SessionId>,
    pub history: Option<HistoryOptions>,
    pub memory: Option<MemoryOptions>,
    pub write_hooks: Option<PathBuf>,
    pub mcp_config: Option<PathBuf>,
    pub lsp: Option<PathBuf>,
    pub embeddings: Option<(String, String)>,
    pub embeddings_database: Option<PathBuf>,
    /// Where sessions are saved; it must exist ([`environment_at`]). Without an
    /// environment a session stays in memory.
    pub environment: Option<EnvironmentRoot>,
    /// The kind of client that opens the session. The first known kind is
    /// kept for the whole application; the model reads it as a fact about
    /// where it runs. Leave unknown in fixtures and embedded use.
    pub client: agentor_protocol::ClientKind,
}

/// What an interactive client's project provides to a session it opens. Both
/// decide which tools the session has, so they are part of building it: the
/// catalog cannot change once a saved question is restored.
#[derive(Default)]
pub(crate) struct ProjectHosts {
    pub delegation: Option<Arc<dyn agentor_team::DelegationSettings>>,
    pub settings: Option<Arc<dyn agentor_tools_host::HostSettings>>,
}

/// Cloning a view shares its session and scoped memory connection.
#[derive(Clone)]
pub struct ConfiguredSession {
    pub session: SessionHandle,
    pub workspace: Workspace,
    pub model: String,
    pub memory: Option<LocalMemory>,
}

#[derive(Debug, thiserror::Error)]
pub enum OpenError {
    #[error(transparent)]
    Setup(#[from] crate::SetupError),
    #[error(transparent)]
    Runtime(#[from] RuntimeError),
    #[error(transparent)]
    Coordination(#[from] CoordinationError),
    #[error(transparent)]
    Hooks(#[from] hooks_check::HooksCheckError),
    #[error(transparent)]
    Mcp(#[from] mcp_check::McpCheckError),
    #[error(transparent)]
    Lsp(#[from] agentor_index::LanguageServerError),
    #[error(transparent)]
    Embeddings(#[from] agentor_model::EmbeddingError),
    #[error(transparent)]
    Memory(#[from] crate::memory::MemoryError),
    #[error(transparent)]
    Catalog(#[from] crate::session_store::CatalogError),
    #[error("a saved session needs an available Agentor environment")]
    NoEnvironment,
    #[error(transparent)]
    Persistence(#[from] Box<dyn Error>),
}

impl Runtime {
    /// Prepares stores and tools before publishing the handle to other views.
    pub fn open_configured(
        &self,
        options: BootstrapOptions<'_>,
        services: SessionServices,
    ) -> Result<ConfiguredSession, OpenError> {
        let home = options.home;
        let policy = options.policy;
        let root = crate::project_data::workspace(options.directory, services.session.is_some())?;
        let config = options.config_path.map(|path| options.directory.join(path));
        let setup = bootstrap(BootstrapOptions {
            directory: root.as_path(),
            config_path: config.as_deref(),
            ..options
        })?;
        self.open_prepared(
            setup,
            home,
            policy,
            services,
            false,
            ProjectHosts::default(),
        )
    }

    pub(crate) fn open_prepared(
        &self,
        setup: crate::Setup,
        home: Option<&Path>,
        policy: crate::PermissionPolicy,
        mut services: SessionServices,
        recall_memory: bool,
        ProjectHosts {
            delegation,
            settings,
        }: ProjectHosts,
    ) -> Result<ConfiguredSession, OpenError> {
        // The client chooses the environment ([`user_environment`] or an
        // explicit place through [`environment_at`]) and creates it: a library
        // does not go into the user's directory on its own.
        let runtime = Arc::new(self.clone());
        if services.client != agentor_protocol::ClientKind::Unknown {
            self.identify_client(services.client);
        }
        if let Some(root) = &services.environment {
            runtime.ensure_environment(root, false);
        }
        let id = match services.session.take() {
            Some(id) => {
                if runtime.environment().is_none() {
                    return Err(OpenError::NoEnvironment);
                }
                id
            }
            None => {
                crate::project_data::attach_project(&setup.root, home, &mut services)?;
                match runtime.environment() {
                    Some(environment) => {
                        SessionCatalog::open(
                            environment,
                            &setup.root,
                            crate::project_data::git_context(&setup.root)?,
                        )?
                        .selected_or_new()?
                        .id
                    }
                    None => crate::SessionId::new("memory")
                        .map_err(|error| OpenError::Persistence(Box::new(error)))?,
                }
            }
        };
        let workspace = match services.write_hooks {
            Some(path) => setup
                .workspace
                .with_write_hooks(hooks_check::load_registry(&path)?),
            None => setup.workspace,
        };
        let root = setup.root.as_path().to_owned();
        let workspace_root = setup.root.clone();
        agentor_diagnostics::Span::current().record("session_id", id.as_str());
        let history = services.history.map(HistoryOptions::open).transpose()?;
        let memory = services
            .memory
            .map(|m| LocalMemory::open(m.database, m.scope))
            .transpose()?;
        let model = setup.session.model().to_owned();
        let mut state = setup.session;
        let mut dispatcher = session_dispatcher(
            &workspace,
            policy,
            setup.editing,
            setup.web_search.clone(),
            self.origin(setup.origin.clone()),
        );
        if let Some(settings) = settings {
            dispatcher.settings().attach(settings);
        }
        dispatcher.set_skill_home(setup.skill_home);
        dispatcher.set_skill_directory(setup.skill_directory);
        if let Some((endpoint, model)) = services.embeddings {
            let cache = services
                .embeddings_database
                .as_ref()
                .map(|path| {
                    agentor_storage::EmbeddingCache::open(path, workspace.root(), &endpoint, &model)
                })
                .transpose()
                .map_err(|error| OpenError::Persistence(Box::new(error)))?;
            dispatcher
                .attach_embeddings(
                    &mut state,
                    agentor_model::HttpEmbeddings::new(&endpoint, model)?,
                    cache,
                )
                .map_err(RuntimeError::from)?;
        }
        if let Some(memory) = &memory {
            dispatcher
                .attach_memory(&mut state, memory.clone())
                .map_err(RuntimeError::from)?;
        }
        if recall_memory {
            crate::project_memory::attach(&mut state, root.clone(), memory.clone());
        }
        if let Some(path) = services.mcp_config {
            dispatcher
                .attach_mcp(&mut state, mcp_check::check(&path)?.into_config())
                .map_err(RuntimeError::from)?;
        } else {
            dispatcher
                .configure_default_mcp(&mut state, home)
                .map_err(RuntimeError::from)?;
        }
        if let Some(path) = services.lsp {
            dispatcher
                .attach_lsp(
                    &mut state,
                    agentor_index::LanguageServer::new(workspace.root(), path, Vec::new())?,
                )
                .map_err(RuntimeError::from)?;
        }
        let runtime = Arc::new(self.clone());
        // The owner conversation's tape: delegation, the team and the session
        // write their records into it and read outcomes from it. The board is
        // restored from it before anything asks whether a team exists: the
        // coordinator's mailbox, the reconciliation of saved workers and the
        // collection of their checkouts all depend on it.
        let owner_tape = runtime.owner_tape(&id, &workspace_root)?;
        if recall_memory && let Some(tape) = &owner_tape {
            runtime
                .coordination()
                .team()
                .bind_tape(tape.clone())
                .map_err(CoordinationError::from)?;
        }
        let coordination = runtime.coordination().with_tape(owner_tape.clone());
        let agent_id = if let Some(settings) = delegation {
            // Advertising agent_start must not create a board, shadow /team create
            // or write to the tape when the user merely opens a conversation.
            let team = coordination.team();
            let mailbox = team
                .exists()
                .then(|| team.shared_team())
                .transpose()
                .map_err(CoordinationError::from)?
                .map(AgentMailbox::coordinator);
            let id = mailbox
                .as_ref()
                .map(|mailbox| mailbox.instance_id().0.clone());
            dispatcher
                .attach_delegation(
                    &mut state,
                    mailbox,
                    Arc::new(coordination.automatic_delegate(settings)),
                )
                .map_err(RuntimeError::from)?;
            id
        } else if recall_memory && coordination.team().exists() {
            let mailbox = AgentMailbox::coordinator(
                coordination
                    .team()
                    .shared_team()
                    .map_err(CoordinationError::from)?,
            );
            let id = mailbox.instance_id().0.clone();
            dispatcher
                .attach_mailbox(&mut state, mailbox)
                .map_err(RuntimeError::from)?;
            Some(id)
        } else {
            None
        };
        let session = SessionHandle::restore(
            runtime,
            state,
            setup.provider,
            workspace.clone(),
            dispatcher,
            history,
            owner_tape.clone(),
        )?;
        if recall_memory && let Some(tape) = owner_tape {
            session
                .pending_input()
                .restore(tape)
                .map_err(|error| OpenError::Persistence(Box::new(error)))?;
        }
        let session = self.register_configured(root, id, session, agent_id)?;
        if recall_memory && let Err(error) = session.coordination().restore_workers() {
            agentor_diagnostics::warn!(event = "worker_restore_failed", %error);
        }
        Ok(ConfiguredSession {
            session,
            workspace,
            model,
            memory,
        })
    }
}

#[derive(Debug, thiserror::Error)]
pub enum TrustError {
    #[error(transparent)]
    Root(#[from] WorkspaceRootError),
    #[error(transparent)]
    Store(#[from] WorkspaceTrustError),
}

/// The user's Agentor Environment, outside the project. The first launch
/// initializes it; a later launch opens it without rewriting. A failure is
/// never a second environment in the checkout.
pub fn user_environment() -> Result<EnvironmentRoot, EnvironmentError> {
    environment_at(EnvironmentRoot::user_default()?)
}

/// The environment at an explicit location: opened when it exists,
/// initialized when it has no database yet. An environment that exists and
/// cannot be opened, such as one of another schema version, is an error and stays
/// as it is. Clients with their own data directory and tests use it instead of
/// [`user_environment`].
pub fn environment_at(root: EnvironmentRoot) -> Result<EnvironmentRoot, EnvironmentError> {
    match root.open() {
        Ok(_) => {}
        Err(EnvironmentError::MissingDatabase { .. }) => drop(root.initialize()?),
        Err(error) => return Err(error),
    }
    Ok(root)
}

/// The tape of the saved session `id` working in `directory`, for a client
/// without a live runtime session (a one-shot command). The session's
/// conversation is created in `environment` on first use.
pub fn session_tape(
    environment: EnvironmentRoot,
    id: &crate::SessionId,
    directory: &Path,
) -> Result<agentor_session_store::SessionTape, Box<dyn Error>> {
    crate::runtime::TapeSource::Root(environment).tape(id, &crate::WorkspaceRoot::new(directory)?)
}

/// Shared interactive launch defaults. Only explicit CLI overrides may change the
/// trust database or deletion policy. The catalog restores the session mode later.
pub fn interactive_policy(
    directory: &Path,
    home: Option<&Path>,
    explicit_session: bool,
    database: Option<PathBuf>,
    confirm_delete: bool,
) -> Result<(crate::PermissionPolicy, Option<PathBuf>), Box<dyn Error>> {
    let root = crate::project_data::workspace(directory, explicit_session)?;
    let database = database.or_else(|| home.map(|home| home.join(".config/agentor/trust.sqlite3")));
    let trust = match database.as_deref() {
        Some(path) => workspace_trust(root.as_path(), path)?,
        None => WorkspaceTrust::Undecided,
    };
    let deletion = if confirm_delete {
        crate::DeletionPolicy::RequireConfirmation
    } else {
        crate::DeletionPolicy::Deny
    };
    Ok((
        crate::PermissionPolicy::new(crate::PermissionMode::ReadOnly, deletion, trust),
        database,
    ))
}

/// Reads only the decision for the canonical workspace, never an ancestor.
pub fn workspace_trust(directory: &Path, database: &Path) -> Result<WorkspaceTrust, TrustError> {
    let root = WorkspaceRoot::new(directory)?;
    let trust = match WorkspaceTrustStore::lookup(database, &root)? {
        Some(WorkspaceTrustDecision::Trusted) => WorkspaceTrust::Trusted,
        Some(WorkspaceTrustDecision::Untrusted) => WorkspaceTrust::Untrusted,
        None => WorkspaceTrust::Undecided,
    };
    agentor_diagnostics::info!(event = "workspace_trust_checked", workspace = %root.as_path().display(), ?trust);
    Ok(trust)
}

pub fn set_workspace_trust(
    directory: &Path,
    database: &Path,
    decision: WorkspaceTrustDecision,
) -> Result<(), TrustError> {
    let root = WorkspaceRoot::new(directory)?;
    WorkspaceTrustStore::record(database, &root, decision)?;
    agentor_diagnostics::info!(event = "workspace_trust_changed", workspace = %root.as_path().display(), ?decision);
    Ok(())
}

pub struct ProfileSummary {
    pub name: String,
    pub model: String,
}

/// Lists validated profiles without exposing provider credentials or prompts.
pub fn profiles(path: &Path) -> Result<Vec<ProfileSummary>, ConfigError> {
    let config = agentor_config::Config::load(path)?;
    Ok(config
        .agent_profiles()
        .map(|(name, profile)| ProfileSummary {
            name: name.to_owned(),
            model: profile
                .model()
                .map_or_else(|| "current".into(), |model| model.id.clone()),
        })
        .collect())
}
