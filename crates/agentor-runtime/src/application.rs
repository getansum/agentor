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
    coordination::{AutomaticDelegation, CoordinationError},
    file_history::FileHistory,
    hooks_check,
    journal::Journal,
    mcp_check,
    memory::{LocalMemory, MemoryScope},
};
pub use agentor_config::ConfigError;
pub use agentor_storage::{HistoryWorkspaceId, WorkspaceTrustDecision};
use agentor_storage::{WorkspaceTrustError, WorkspaceTrustStore};
use agentor_workspace::WorkspaceRootError;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct JournalOptions {
    pub database: PathBuf,
    pub id: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HistoryOptions {
    pub journal_database: PathBuf,
    pub version_database: PathBuf,
    pub workspace: HistoryWorkspaceId,
}

impl HistoryOptions {
    pub fn open(self) -> Result<FileHistory, Box<dyn Error>> {
        FileHistory::open(self.journal_database, self.version_database, self.workspace)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MemoryOptions {
    pub database: PathBuf,
    pub scope: MemoryScope,
}

/// Without an explicit journal, use the project-local session catalog.
#[derive(Clone, Default)]
pub struct SessionServices {
    pub journal: Option<JournalOptions>,
    pub history: Option<HistoryOptions>,
    pub memory: Option<MemoryOptions>,
    pub write_hooks: Option<PathBuf>,
    pub mcp_config: Option<PathBuf>,
    pub lsp: Option<PathBuf>,
    pub embeddings: Option<(String, String)>,
    pub embeddings_database: Option<PathBuf>,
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
    Storage(#[from] agentor_storage::StorageError),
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
        let root = crate::project_data::workspace(options.directory, services.journal.is_some())?;
        let config = options.config_path.map(|path| options.directory.join(path));
        let setup = bootstrap(BootstrapOptions {
            directory: root.as_path(),
            config_path: config.as_deref(),
            ..options
        })?;
        self.open_prepared(setup, home, policy, services, false, None)
    }

    pub(crate) fn open_prepared(
        &self,
        setup: crate::Setup,
        home: Option<&Path>,
        policy: crate::PermissionPolicy,
        mut services: SessionServices,
        recall_memory: bool,
        delegation: Option<AutomaticDelegation>,
    ) -> Result<ConfiguredSession, OpenError> {
        let journal_options = match services.journal.take() {
            Some(options) => options,
            None => {
                let mut project =
                    crate::project_data::ProjectData::open(&setup.root, home, &mut services)?;
                let entry = project.store.register_session(&project.catalog_key, None)?;
                JournalOptions {
                    database: project.database,
                    id: entry.id.as_str().into(),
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
        let journal = Journal::open(journal_options.database, &journal_options.id, setup.root)?;
        let id = journal.id().clone();
        agentor_diagnostics::Span::current().record("session_id", id.as_str());
        let history = services.history.map(HistoryOptions::open).transpose()?;
        let memory = services
            .memory
            .map(|m| LocalMemory::open(m.database, m.scope))
            .transpose()?;
        let model = setup.session.model().to_owned();
        let mut state = setup.session;
        let mut dispatcher =
            crate::tools::Dispatcher::new(&workspace, policy).with_editing(setup.editing);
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
            dispatcher.configure_default_mcp(&mut state, home)?;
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
        let coordination = runtime.coordination();
        if recall_memory {
            journal
                .bind_team(&coordination.team())
                .map_err(CoordinationError::from)?;
        }
        let agent_id = if let Some(settings) = delegation {
            // Advertising agent_start must not create a board, shadow /team create
            // or write to the journal when the user merely opens a conversation.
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
                    coordination.automatic_delegate(settings),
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
        let queue_store = recall_memory.then(|| journal.pending_input_store());
        let session = SessionHandle::restore(
            runtime,
            state,
            setup.provider,
            workspace.clone(),
            dispatcher,
            Some(journal),
            history,
        )?;
        if let Some(store) = queue_store {
            session
                .pending_input()
                .restore_with_store(store, id.clone())
                .map_err(|error| OpenError::Persistence(Box::new(error)))?;
        }
        let session = self.register_configured(root, id, session, agent_id)?;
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

/// Shared interactive launch defaults. Only explicit CLI overrides may change the
/// trust database or deletion policy. The catalog restores the session mode later.
pub fn interactive_policy(
    directory: &Path,
    home: Option<&Path>,
    explicit_journal: bool,
    database: Option<PathBuf>,
    confirm_delete: bool,
) -> Result<(crate::PermissionPolicy, Option<PathBuf>), Box<dyn Error>> {
    let root = crate::project_data::workspace(directory, explicit_journal)?;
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
