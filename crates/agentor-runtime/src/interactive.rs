//! Interactive session selection. Credentials, initial trust, hooks and service
//! connections come from the launch. Temporary trust belongs to a live conversation.
use std::{collections::HashMap, error::Error, path::PathBuf, sync::Arc};

use agentor_config::Config;
use agentor_storage::{SessionEntry, SessionStore};
use serde::{Deserialize, Serialize};

use crate::{
    BootstrapOptions, PermissionMode, PermissionPolicy, Runtime, SessionId,
    application::{ConfiguredSession, JournalOptions, SessionServices},
    bootstrap_configured,
    coordination::AutomaticDelegation,
    journal::Journal,
    project_data::{self, ModeKey, ProjectData},
};

#[derive(Serialize, Deserialize)]
#[serde(remote = "PermissionMode", rename_all = "kebab-case")]
enum Mode {
    ReadOnly,
    ReadWrite,
    Bypass,
}

#[derive(Clone, Serialize, Deserialize)]
struct Choices {
    #[serde(with = "Mode", default = "read_only")]
    mode: PermissionMode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    mode_tag: Option<String>,
    model: Option<String>,
    profile: Option<String>,
}

impl Choices {
    fn encode(&self, key: Option<&ModeKey>, id: &str) -> Result<String> {
        let mut saved = self.clone();
        saved.mode_tag = match key {
            Some(key) if self.mode != PermissionMode::ReadOnly => {
                key.tag(id, &format!("{:?}", self.mode), true)?
            }
            _ => None,
        };
        Ok(serde_json::to_string(&saved)?)
    }
    fn restore(config: &Config, entry: &SessionEntry, key: Option<&ModeKey>) -> Result<Self> {
        let mut choices: Self = serde_json::from_str(&entry.settings)?;
        if let Some(key) = key
            && choices.mode != PermissionMode::ReadOnly
        {
            let expected = key.tag(entry.id.as_str(), &format!("{:?}", choices.mode), false)?;
            if expected.is_none() || choices.mode_tag != expected {
                choices.mode = PermissionMode::ReadOnly;
            }
        }
        if choices
            .profile
            .as_deref()
            .is_some_and(|name| config.agent_profile(name).is_none())
        {
            tracing::warn!(event = "saved_profile_unavailable");
            choices.profile = None;
        }
        if choices
            .model
            .as_deref()
            .is_some_and(|key| config.model(key).is_none())
        {
            tracing::warn!(event = "saved_model_unavailable");
            choices.model = None;
        }
        Ok(choices)
    }
}

fn read_only() -> PermissionMode {
    PermissionMode::ReadOnly
}

struct Catalog {
    mode_key: Option<ModeKey>,
    store: SessionStore,
    database: PathBuf,
    key: String,
}

/// Controls the foreground session. Prepare a replacement before changing focus,
/// so a failed provider or journal restore leaves the previous session usable.
pub struct InteractiveSessions {
    runtime: Runtime,
    // Changing focus must not drop the task service or the manual workflow.
    open: HashMap<i64, (ConfiguredSession, CachedSettings)>,
    directory: PathBuf,
    project_instructions: Arc<[(PathBuf, String)]>,
    config: Arc<Config>,
    services: SessionServices,
    policy: PermissionPolicy,
    catalog: Catalog,
    current: SessionEntry,
    choices: Choices,
    delegation: bool,
}

#[derive(Clone)]
struct CachedSettings {
    encoded: String,
    mode: PermissionMode,
}

type Result<T> = std::result::Result<T, Box<dyn Error>>;

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub enum LaunchSession {
    #[default]
    Default,
    New(String),
    Resume(i64),
    Last,
    Fork {
        number: i64,
        title: String,
    },
}

impl InteractiveSessions {
    pub fn open(
        options: BootstrapOptions<'_>,
        services: SessionServices,
        mode: Option<PermissionMode>,
    ) -> Result<(Self, ConfiguredSession)> {
        let enabled = AutomaticDelegation::authorize(options.policy).is_ok();
        Self::open_with_delegation(options, services, mode, enabled)
    }

    /// `delegation` controls read-only workers for this launch. It is
    /// never restored from the persisted conversation settings.
    pub fn open_with_delegation(
        options: BootstrapOptions<'_>,
        services: SessionServices,
        mode: Option<PermissionMode>,
        delegation: bool,
    ) -> Result<(Self, ConfiguredSession)> {
        Self::launch(options, services, mode, delegation, LaunchSession::Default)
    }

    pub fn launch(
        options: BootstrapOptions<'_>,
        mut services: SessionServices,
        mode: Option<PermissionMode>,
        delegation: bool,
        selection: LaunchSession,
    ) -> Result<(Self, ConfiguredSession)> {
        if selection != LaunchSession::Default && services.journal.is_some() {
            return Err(
                "Session selection cannot be combined with --session-db or --session".into(),
            );
        }
        if delegation {
            AutomaticDelegation::authorize(options.policy)?;
        }
        let config = match options.config_path {
            Some(path) => Config::load(options.directory.join(path))?,
            None => Config::discover(options.home, options.directory)?,
        };
        let root = project_data::workspace(options.directory, services.journal.is_some())?;
        let project_instructions = if config.agents_md() {
            agentor_config::project_instructions(root.as_path(), options.directory)?
        } else {
            Vec::new()
        };
        let implicit_memory = services.journal.is_none() && services.memory.is_none();
        let (mut catalog, id) = if let Some(j) = &services.journal {
            let database = options.directory.join(&j.database);
            let store = SessionStore::open(&database)?;
            let id = SessionId::new(&j.id)?;
            Journal::status(&database, &id, &root)?;
            let key = root
                .as_path()
                .to_str()
                .ok_or("Explicit journal needs UTF-8 workspace")?
                .to_owned();
            (
                Catalog {
                    store,
                    database,
                    key,
                    mode_key: None,
                },
                Some(id),
            )
        } else {
            let ProjectData {
                store,
                database,
                mode_key,
                catalog_key,
            } = ProjectData::open(&root, options.home, &mut services)?;
            (
                Catalog {
                    store,
                    database,
                    key: catalog_key,
                    mode_key: Some(mode_key),
                },
                None,
            )
        };
        if implicit_memory
            && let Some(memory) = &services.memory
            && crate::memory::LocalMemory::open(&memory.database, memory.scope.clone()).is_err()
        {
            tracing::warn!(
                event = "project_memory_unavailable",
                reason = "database_open_failed"
            );
            services.memory = None;
        }
        let select = selection != LaunchSession::Default;
        let lookup = |number| -> Result<SessionEntry> {
            catalog
                .store
                .catalog(&catalog.key)?
                .into_iter()
                .find(|entry| entry.number == number)
                .ok_or_else(|| format!("Unknown session #{number}. Run 'agentor sessions'.").into())
        };
        let (entry, title) = match selection {
            LaunchSession::Default => (
                Some(catalog.store.register_session(&catalog.key, id.as_ref())?),
                None,
            ),
            LaunchSession::New(title) => (None, Some(title)),
            LaunchSession::Last => (
                Some(
                    catalog
                        .store
                        .catalog(&catalog.key)?
                        .into_iter()
                        .find(|entry| entry.active)
                        .ok_or("No previously selected session. Run 'agentor new'.")?,
                ),
                None,
            ),
            LaunchSession::Resume(number) => (Some(lookup(number)?), None),
            LaunchSession::Fork { number, title } => (Some(lookup(number)?), Some(title)),
        };
        let mut choices = match &entry {
            Some(entry) => Choices::restore(&config, entry, catalog.mode_key.as_ref())?,
            None => Choices {
                mode: PermissionMode::ReadOnly,
                mode_tag: None,
                profile: None,
                model: None,
            },
        };
        if let Some(mode) = mode {
            choices.mode = mode;
        }
        if let Some(name) = options.profile {
            choices.profile = Some(name.into());
            choices.model = None;
        }
        let created = title.is_some();
        let entry = if let Some(title) = title {
            let source = entry.as_ref().map(|entry| &entry.id);
            catalog.store.create_session_checked(
                &catalog.key,
                &title,
                source,
                crate::journal::validate_fork,
            )?
        } else {
            entry.ok_or("No session selected")?
        };
        let number = entry.number;
        let mut sessions = Self {
            runtime: Runtime::default(),
            open: HashMap::new(),
            directory: root.as_path().to_owned(),
            project_instructions: project_instructions.into(),
            config: Arc::new(config),
            services,
            policy: options.policy,
            catalog,
            current: entry.clone(),
            choices: choices.clone(),
            delegation,
        };
        let view = match sessions.activate(entry, choices, select) {
            Ok(view) => view,
            Err(error) => {
                if created {
                    sessions
                        .catalog
                        .store
                        .delete_session(&sessions.catalog.key, number)?;
                }
                return Err(error);
            }
        };
        Ok((sessions, view))
    }

    fn activate(
        &mut self,
        mut entry: SessionEntry,
        mut choices: Choices,
        select: bool,
    ) -> Result<ConfiguredSession> {
        let number = entry.number;
        // A cloned handle can complete a turn while we restore the replacement.
        let revision = self
            .open
            .get(&number)
            .map(|(view, _)| view.session.snapshot().revision);
        if let Some((previous, _)) = self.open.get(&number) {
            previous.session.check_replaceable()?;
        }
        // Only a live view of this same conversation may carry a temporary grant.
        let base = match self.open.get(&number) {
            Some((view, _))
                if view.session.snapshot().session_id.as_deref() == Some(entry.id.as_str()) =>
            {
                view.session.permission_policy()?
            }
            _ => self.policy,
        };
        let policy = base.with_mode(choices.mode);
        let profile = choices.profile.as_deref();
        let setup = bootstrap_configured(
            &self.directory,
            &self.config,
            profile,
            policy,
            choices.model.as_deref(),
            &self.project_instructions,
        )?;
        let model = choices.model.get_or_insert_with(|| {
            let model = profile
                .and_then(|name| self.config.agent_profile(name))
                .map_or(self.config.default_model(), |p| p.model());
            format!("{}/{}", model.provider_name, model.alias)
        });
        let mut services = self.services.clone();
        services.journal = Some(JournalOptions {
            database: self.catalog.database.clone(),
            id: entry.id.as_str().into(),
        });
        let previous = self.open.get(&number).map(|(view, _)| &view.session);
        let runtime = previous.map_or_else(
            || self.runtime.conversation_scope(),
            |session| session.runtime().foreground_scope(),
        );
        let delegation = self.delegation.then(|| AutomaticDelegation {
            project_journal: self.project_journal(),
            config: Arc::clone(&self.config),
            instructions: Arc::clone(&self.project_instructions),
            profile: choices.profile.clone(),
            model: model.clone(),
        });
        let view = runtime.open_prepared(setup, None, policy, services, true, delegation)?;
        view.session
            .pending_input()
            .restore(&self.catalog.database, entry.id.clone())?;
        let mut commit = || -> Result<()> {
            let c = &mut self.catalog;
            let settings = choices.encode(c.mode_key.as_ref(), entry.id.as_str())?;
            if select || entry.settings != settings {
                entry.settings = settings;
                c.store.update_session(&c.key, &mut entry, select)?;
            }
            Ok(())
        };
        if let Some((previous, _)) = self.open.get(&number) {
            if !self.delegation {
                view.session
                    .retain_coordinator(&previous.session, choices.profile.clone())?;
            }
            previous
                .session
                .runtime()
                .close_after(&previous.session, true, || -> Result<()> {
                    if Some(previous.session.snapshot().revision) != revision {
                        return Err(crate::RuntimeError::Busy.into());
                    }
                    commit()
                })?;
        } else {
            commit()?;
        }
        self.open.insert(
            number,
            (
                view.clone(),
                CachedSettings {
                    encoded: entry.settings.clone(),
                    mode: choices.mode,
                },
            ),
        );
        self.current = entry;
        self.choices = choices;
        Ok(view)
    }

    pub fn profile(&self) -> Option<&str> {
        self.choices.profile.as_deref()
    }
    pub fn model(&self) -> Option<&str> {
        self.choices.model.as_deref()
    }
    pub fn models(&self) -> impl Iterator<Item = &str> {
        self.config.models()
    }
    pub fn profiles(&self) -> impl Iterator<Item = &str> {
        self.config.agent_profiles().map(|(name, _)| name)
    }
    pub fn current(&self) -> &SessionEntry {
        &self.current
    }

    /// Already open conversations other than the foreground one. Does not restore
    /// closed journals or change focus. Refresh this list after a focus change.
    pub fn background_sessions(&self) -> Vec<(i64, crate::SessionHandle)> {
        self.open
            .iter()
            .filter(|(number, _)| **number != self.current.number)
            .map(|(&number, (view, _))| (number, view.session.clone()))
            .collect()
    }

    /// All live conversations, including the current one, for explicit shutdown.
    pub fn open_sessions(&self) -> Vec<crate::SessionHandle> {
        self.open
            .values()
            .map(|(view, _)| view.session.clone())
            .collect()
    }

    pub fn change_model(&mut self, model: Option<&str>) -> Result<ConfiguredSession> {
        self.activate(
            self.current.clone(),
            Choices {
                model: model.map(str::to_owned),
                ..self.choices.clone()
            },
            false,
        )
    }
    pub fn change_profile(&mut self, profile: Option<&str>) -> Result<ConfiguredSession> {
        self.activate(
            self.current.clone(),
            Choices {
                profile: profile.map(str::to_owned),
                model: None,
                ..self.choices.clone()
            },
            false,
        )
    }
    /// Grant trust after explicit operator confirmation for this live conversation only.
    /// A stored refusal cannot be overridden. Never persist this in session settings.
    pub fn trust_session(&mut self) -> Result<()> {
        let (view, _) = self
            .open
            .get(&self.current.number)
            .ok_or(crate::RuntimeError::Closed)?;
        view.session.trust_session(
            self.config
                .agents_md()
                .then_some(&self.project_instructions),
        )?;
        Ok(())
    }

    /// Automatic workers require launch authorization; coding also needs the local journal.
    pub fn automatic_delegation(&self) -> bool {
        self.delegation
    }

    pub fn project_journal(&self) -> bool {
        self.catalog.mode_key.is_some()
    }

    /// Update the active tool policy and saved setting under the same session lock.
    pub fn change_mode(&mut self, mode: PermissionMode) -> Result<()> {
        let number = self.current.number;
        let session = self
            .open
            .get(&number)
            .ok_or(crate::RuntimeError::Closed)?
            .0
            .session
            .clone();
        session.change_mode(mode, || {
            self.remember_mode(mode)
                .map_err(|error| crate::RuntimeError::Persistence(error.to_string()))
        })?;
        Ok(())
    }

    fn remember_mode(&mut self, mode: PermissionMode) -> Result<()> {
        if self.choices.mode == mode {
            return Ok(());
        }
        let choices = Choices {
            mode,
            ..self.choices.clone()
        };
        {
            let c = &mut self.catalog;
            let mut e = self.current.clone();
            e.settings = choices.encode(c.mode_key.as_ref(), e.id.as_str())?;
            c.store.update_session(&c.key, &mut e, false)?;
            if let Some((_, settings)) = self.open.get_mut(&e.number) {
                settings.encoded.clone_from(&e.settings);
                settings.mode = mode;
            }
            self.current = e;
        }
        self.choices = choices;
        Ok(())
    }

    pub fn list(&self) -> Result<Vec<SessionEntry>> {
        let c = &self.catalog;
        Ok(c.store.catalog(&c.key)?)
    }
    pub fn switch(&mut self, number: i64) -> Result<ConfiguredSession> {
        let mut e = self
            .list()?
            .into_iter()
            .find(|e| e.number == number)
            .ok_or("Unknown workspace session")?;
        let choices = Choices::restore(&self.config, &e, self.catalog.mode_key.as_ref())?;
        // Another process may have changed the provider or permissions while
        // this view was in the background. Never pair stale tools with new choices.
        if let Some((view, settings)) = self.open.get(&number).cloned()
            && settings.encoded == e.settings
            // Removing the user key invalidates elevated modes even for an unchanged row.
            && settings.mode == choices.mode
            && view.session.snapshot().session_id.as_deref() == Some(e.id.as_str())
        {
            let catalog = &mut self.catalog;
            catalog.store.update_session(&catalog.key, &mut e, true)?;
            self.current = e;
            self.choices = choices;
            return Ok(view);
        }
        self.activate(e, choices, true)
    }
    pub fn create(&mut self, title: &str, fork: bool) -> Result<ConfiguredSession> {
        let source = fork.then_some(&self.current.id);
        let c = &mut self.catalog;
        let e =
            c.store
                .create_session_checked(&c.key, title, source, crate::journal::validate_fork)?;
        let number = e.number;
        let result = self.activate(e, self.choices.clone(), true);
        if result.is_err() {
            self.delete(number)?;
        }
        result
    }
    pub fn rename(&mut self, title: &str) -> Result<()> {
        let mut e = self.current.clone();
        e.title = title.into();
        let c = &mut self.catalog;
        c.store.update_session(&c.key, &mut e, false)?;
        self.current = e;
        Ok(())
    }
    pub fn delete(&mut self, number: i64) -> Result<()> {
        if self.current.number == number {
            return Err("Switch to another session before deleting this one".into());
        }
        if let Some((view, _)) = self.open.get(&number).cloned() {
            view.session.check_replaceable()?;
            let coordination = view.session.coordination();
            if coordination.team().exists() && !coordination.list()?.is_empty() {
                return Err("Close the background agents before deleting this session.".into());
            }
            let c = &mut self.catalog;
            view.session
                .runtime()
                .close_after(&view.session, true, || -> Result<()> {
                    Ok(c.store.delete_session(&c.key, number)?)
                })?;
            self.open.remove(&number);
            return Ok(());
        }
        let c = &mut self.catalog;
        Ok(c.store.delete_session(&c.key, number)?)
    }
}

impl crate::SessionHandle {
    fn check_replaceable(&self) -> Result<()> {
        self.permission_policy()?;
        if self.workflow()?.active().is_some() {
            return Err("Save and close the manual workflow before replacing this session.".into());
        }
        if self
            .list_tasks()?
            .iter()
            .any(|task| task.finished_at.is_none())
        {
            return Err(
                "Wait for background tasks or stop them before replacing this session.".into(),
            );
        }
        Ok(())
    }
}
