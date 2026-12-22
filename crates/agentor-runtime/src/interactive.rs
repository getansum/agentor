//! Interactive session selection. Credentials, initial trust, hooks and service
//! connections come from the launch. Temporary trust belongs to a live conversation.
use std::{collections::HashMap, error::Error, path::PathBuf, sync::Arc};

use agentor_config::Config;
pub use agentor_storage::DialogueCursor;
use agentor_storage::{DialoguePageStart, SessionEntry, SessionStore};
use serde::{Deserialize, Serialize};

use crate::{
    BootstrapOptions, PermissionMode, PermissionPolicy, Runtime, SessionId,
    application::{ConfiguredSession, JournalOptions, SessionServices},
    bootstrap_configured,
    journal::Journal,
    project_data::{self, ModeKey, ProjectData},
    saved_sessions::SessionReadError,
};

mod desktop_queue;
pub use crate::journal::SavedDialoguePage;
pub use desktop_queue::{DesktopFollowUp, TurnChoices};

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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    reasoning_effort: Option<agentor_protocol::ReasoningEffort>,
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
        Self::decode(config, &entry.settings, entry.id.as_str(), key)
    }

    fn decode(config: &Config, settings: &str, id: &str, key: Option<&ModeKey>) -> Result<Self> {
        let mut choices: Self = serde_json::from_str(settings)?;
        if let Some(key) = key
            && choices.mode != PermissionMode::ReadOnly
        {
            let expected = key.tag(id, &format!("{:?}", choices.mode), false)?;
            if expected.is_none() || choices.mode_tag != expected {
                choices.mode = PermissionMode::ReadOnly;
            }
        }
        if choices
            .profile
            .as_deref()
            .is_some_and(|name| config.agent_profile(name).is_none())
        {
            agentor_diagnostics::warn!(event = "saved_profile_unavailable");
            choices.profile = None;
        }
        if choices
            .model
            .as_deref()
            .is_some_and(|key| config.model(key).is_none())
        {
            agentor_diagnostics::warn!(event = "saved_model_unavailable");
            choices.model = None;
            choices.reasoning_effort = None;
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

impl Catalog {
    fn new_choices(&self, config: &Config, mut fallback: Choices) -> Result<Choices> {
        fallback.reasoning_effort = None;
        let (model, mode) = self.store.session_preferences(&self.key)?;
        if let Some(model) = model {
            fallback.model = config.model(&model).map(|_| model);
        }
        if let Some(settings) = mode {
            // Empty IDs aren't valid session IDs: session tags cannot authorize defaults.
            fallback.mode = Choices::decode(config, &settings, "", self.mode_key.as_ref())
                .map_or(PermissionMode::ReadOnly, |choices| choices.mode);
        }
        Ok(fallback)
    }

    fn remember(&self, model: Option<&str>, mode: Option<PermissionMode>) -> Result<()> {
        let settings = mode
            .map(|mode| {
                Choices {
                    mode,
                    mode_tag: None,
                    model: None,
                    profile: None,
                    reasoning_effort: None,
                }
                .encode(self.mode_key.as_ref(), "")
            })
            .transpose()?;
        Ok(self
            .store
            .remember_preferences(&self.key, model, settings.as_deref())?)
    }
}

/// Controls the foreground session. Prepare a replacement before changing focus,
/// so a failed provider or journal restore leaves the previous session usable.
pub struct InteractiveSessions {
    runtime: Runtime,
    // Changing focus must not drop the task service or the manual workflow.
    open: HashMap<i64, (ConfiguredSession, CachedSettings)>,
    directory: PathBuf,
    launch_directory: PathBuf,
    home: Option<PathBuf>,
    project_instructions: Arc<crate::instructions::WorkspaceInstructions>,
    config: Arc<Config>,
    models: crate::model_catalog::Catalog,
    services: SessionServices,
    policy: PermissionPolicy,
    catalog: Catalog,
    current: SessionEntry,
    choices: Choices,
    delegation: bool,
}

#[derive(Clone)]
struct CachedSettings {
    choices: Choices,
    policy: Arc<std::sync::Mutex<(String, PermissionMode)>>,
    model_info: String,
}

impl CachedSettings {
    fn policy(&self) -> std::sync::MutexGuard<'_, (String, PermissionMode)> {
        self.policy
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

type Result<T> = std::result::Result<T, Box<dyn Error>>;

struct Prepared {
    entry: SessionEntry,
    choices: Choices,
    revision: Option<u64>,
    view: ConfiguredSession,
    model_info: String,
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub enum LaunchSession {
    #[default]
    Default,
    New(String),
    Resume(i64),
    /// Restore the same saved session, rejecting a number that has been reused.
    Restore {
        number: i64,
        id: String,
    },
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
        let enabled = agentor_team::coordination::authorize_automatic(options.policy).is_ok();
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
        services: SessionServices,
        mode: Option<PermissionMode>,
        delegation: bool,
        selection: LaunchSession,
    ) -> Result<(Self, ConfiguredSession)> {
        Self::launch_with_picker(options, services, mode, delegation, selection, |_| Ok(None))
    }

    pub fn launch_with_picker(
        options: BootstrapOptions<'_>,
        mut services: SessionServices,
        mode: Option<PermissionMode>,
        delegation: bool,
        selection: LaunchSession,
        pick: impl FnOnce(&[String]) -> Result<Option<usize>>,
    ) -> Result<(Self, ConfiguredSession)> {
        if selection != LaunchSession::Default && services.journal.is_some() {
            return Err(
                "Session selection cannot be combined with --session-db or --session".into(),
            );
        }
        if delegation {
            agentor_team::coordination::authorize_automatic(options.policy)?;
        }
        let config_path = options.config_path.map(|path| options.directory.join(path));
        let config = match &config_path {
            Some(path) => Config::load(path)?,
            None => Config::discover(options.home, options.directory)?,
        };
        let root = project_data::workspace(options.directory, services.journal.is_some())?;
        let project_instructions = crate::instructions::WorkspaceInstructions::load(
            &config,
            root.as_path(),
            options.directory,
            options.home,
            config_path.as_deref(),
        )?;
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
            agentor_diagnostics::warn!(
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
        // Desktop focus knows both the display number and the persisted journal ID.
        let restore = |number: i64, id: String| -> Result<SessionEntry> {
            if !id.is_empty() {
                let entry = catalog
                    .store
                    .catalog(&catalog.key)?
                    .into_iter()
                    .find(|entry| entry.id.as_str() == id && entry.number == number)
                    .ok_or_else(|| format!("Saved session #{number} no longer matches {id}."))?;
                return Ok(entry);
            }
            lookup(number)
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
            LaunchSession::Restore { number, id } => (Some(restore(number, id)?), None),
            LaunchSession::Fork { number, title } => (Some(lookup(number)?), Some(title)),
        };
        let models = crate::model_catalog::Catalog::open(config, options.home);
        let config = models.config();
        let mut choices = match &entry {
            Some(entry) => Choices::restore(&config, entry, catalog.mode_key.as_ref())?,
            None => Choices {
                mode: PermissionMode::ReadOnly,
                mode_tag: None,
                profile: None,
                model: None,
                reasoning_effort: None,
            },
        };
        if entry.is_none() {
            choices = catalog.new_choices(&config, choices)?;
        }
        let mut picked = false;
        if let Some(mode) = mode {
            choices.mode = mode;
        }
        if let Some(name) = options.profile {
            choices.profile = Some(name.into());
            if config
                .agent_profile(name)
                .is_none_or(|profile| profile.model().is_some())
            {
                choices.model = None;
                choices.reasoning_effort = None;
            }
        }
        let needs_model = choices.profile.as_deref().is_none_or(|name| {
            config
                .agent_profile(name)
                .is_some_and(|profile| profile.model().is_none())
        });
        if choices.model.is_none() && needs_model && config.default_model().is_none() {
            let recent = catalog
                .store
                .catalog(&catalog.key)?
                .into_iter()
                .filter_map(|e| {
                    let model = serde_json::from_str::<Choices>(&e.settings).ok()?.model?;
                    config
                        .model(&model)
                        .map(|_| ((e.last_active, e.number), model))
                })
                .max_by_key(|(order, _)| *order)
                .map(|(_, key)| key);
            let keys: Vec<_> = config.models().map(str::to_owned).collect();
            choices.model = Some(match (recent, keys.as_slice()) {
                (Some(key), _) => key,
                (_, []) => {
                    let failed = models.snapshot.failed.join(", ");
                    return Err(format!("No available models. Check GET /models or configure an alias. Failed providers: {failed}").into());
                }
                (_, [only]) => only.clone(),
                _ => {
                    picked = true;
                    pick(&keys)?
                        .and_then(|i| keys.get(i).cloned())
                        .ok_or_else(|| crate::SetupError::ModelRequired(keys.join(", ")))?
                }
            });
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
            launch_directory: options.directory.canonicalize()?,
            home: options.home.map(ToOwned::to_owned),
            project_instructions: project_instructions.into(),
            config: Arc::new(config),
            models,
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
        sessions.save_preferences(if picked { sessions.model() } else { None }, mode);
        Ok((sessions, view))
    }

    // An accepted selection stays in effect even if saving the default fails.
    fn save_preferences(&self, model: Option<&str>, mode: Option<PermissionMode>) {
        if (model.is_some() || mode.is_some())
            && let Err(error) = self.catalog.remember(model, mode)
        {
            agentor_diagnostics::warn!(event = "session_preferences_not_saved", %error);
        }
    }

    fn activate(
        &mut self,
        entry: SessionEntry,
        choices: Choices,
        select: bool,
    ) -> Result<ConfiguredSession> {
        let prepared = self.prepare(entry, choices)?;
        self.publish(prepared, select, None)
    }

    fn prepare(&mut self, entry: SessionEntry, mut choices: Choices) -> Result<Prepared> {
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
        let policy = if self.workspace_trusted() {
            self.policy
        } else {
            base
        }
        .with_mode(choices.mode);
        let profile = choices.profile.as_deref();
        let agent = profile.and_then(|name| self.config.agent_profile(name));
        if choices.model.is_none() && agent.is_some_and(|profile| profile.model().is_none()) {
            choices.model = self
                .open
                .get(&number)
                .and_then(|(_, cache)| cache.choices.model.clone());
        }
        if choices.model.is_none()
            && agent.and_then(|profile| profile.model()).is_none()
            && self.config.default_model().is_none()
        {
            choices.model = self.choices.model.clone().or_else(|| {
                self.config
                    .models()
                    .next()
                    .filter(|_| self.config.models().count() == 1)
                    .map(str::to_owned)
            });
        }
        let mut setup = bootstrap_configured(
            &self.directory,
            &self.config,
            profile,
            policy,
            choices.model.as_deref(),
            &self.project_instructions,
        )?;
        setup.skill_directory = Some(self.launch_directory.clone());
        if choices.model.is_none() {
            let model = agent
                .and_then(|profile| profile.model())
                .or_else(|| {
                    self.config
                        .default_or_single_model()
                        .map(|(model, _)| model)
                })
                .ok_or("No default model")?;
            choices.model = Some(format!("{}/{}", model.provider_name, model.alias));
        }
        let model = choices.model.as_ref().ok_or("No selected model")?;
        let (selected, format) = self.config.model(model).ok_or("Unknown selected model")?;
        if let Some(effort) = choices.reasoning_effort {
            crate::model_catalog::check_reasoning_effort(&self.config, selected, effort)?;
            setup.session.set_reasoning_effort(Some(effort));
        }
        let model_info = format!(
            "{}\nEdit format: {format:?}",
            self.models
                .snapshot
                .info(&self.models.base, model, selected)
        );
        if let Some((name, _)) = model.split_once('/') {
            self.models.observe(&mut setup.session, name);
        }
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
        let delegation = self.delegation.then(|| {
            Arc::new(crate::team_host::RuntimeDelegation {
                project_journal: self.project_journal(),
                config: Arc::clone(&self.config),
                instructions: Arc::clone(&self.project_instructions),
                profile: choices.profile.clone(),
                model: model.clone(),
            }) as Arc<dyn agentor_team::DelegationSettings>
        });
        let mut view = runtime.open_prepared(
            setup,
            self.home.as_deref(),
            policy,
            services,
            true,
            delegation,
        )?;
        // Keep the provider id inside the session; show the user's configuration
        // key instead of a canonical `gpt://...` URI in the client status line.
        view.model = model.clone();
        Ok(Prepared {
            entry,
            choices,
            revision,
            view,
            model_info,
        })
    }

    fn publish(
        &mut self,
        prepared: Prepared,
        select: bool,
        adapted: Option<bool>,
    ) -> Result<ConfiguredSession> {
        let Prepared {
            mut entry,
            choices,
            revision,
            view,
            model_info,
        } = prepared;
        let number = entry.number;
        let mut commit = || -> Result<()> {
            let c = &mut self.catalog;
            let settings = choices.encode(c.mode_key.as_ref(), entry.id.as_str())?;
            if let Some(changed) = adapted {
                entry.settings = settings;
                view.session
                    .commit_model(changed, &mut c.store, &c.key, &mut entry)?;
            } else if select || entry.settings != settings {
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
                    model_info,
                    choices: choices.clone(),
                    policy: Arc::new(std::sync::Mutex::new((
                        entry.settings.clone(),
                        choices.mode,
                    ))),
                },
            ),
        );
        if select || number == self.current.number {
            self.current = entry;
            self.choices = choices;
        }
        Ok(view)
    }

    pub fn profile(&self) -> Option<&str> {
        self.choices.profile.as_deref()
    }
    pub fn model(&self) -> Option<&str> {
        self.choices.model.as_deref()
    }
    /// The session override, distinct from the configured model default.
    pub fn reasoning_effort(&self) -> Option<agentor_protocol::ReasoningEffort> {
        self.choices.reasoning_effort
    }

    pub fn reasoning_efforts(&self, key: &str) -> Vec<agentor_protocol::ReasoningEffort> {
        self.config.model(key).map_or_else(Vec::new, |(model, _)| {
            crate::model_catalog::reasoning_efforts(&self.config, model)
        })
    }

    pub fn configured_reasoning_effort(
        &self,
        key: &str,
    ) -> Option<agentor_protocol::ReasoningEffort> {
        self.config.model(key)?.0.reasoning_effort
    }

    pub fn current_reasoning_effort(&self) -> Option<agentor_protocol::ReasoningEffort> {
        self.reasoning_effort()
            .or_else(|| self.configured_reasoning_effort(self.model()?))
    }

    pub fn current_reasoning_efforts(&self) -> Vec<agentor_protocol::ReasoningEffort> {
        self.model()
            .map_or_else(Vec::new, |key| self.reasoning_efforts(key))
    }

    pub async fn change_reasoning_effort(
        &mut self,
        reasoning_effort: Option<agentor_protocol::ReasoningEffort>,
    ) -> Result<ConfiguredSession> {
        let number = self.current.number;
        let (view, cache) = self.open.get(&number).ok_or(crate::RuntimeError::Closed)?;
        if cache.choices.reasoning_effort == reasoning_effort {
            return Ok(view.clone());
        }
        let choices = Choices {
            reasoning_effort,
            ..cache.choices.clone()
        };
        self.reconfigure(number, choices).await
    }

    pub fn models(&self) -> impl Iterator<Item = &str> {
        self.models.base.models().chain(
            self.config
                .models()
                .filter(|key| self.models.base.model(key).is_none()),
        )
    }
    pub fn model_detail(&self, key: &str) -> Option<String> {
        let (m, _) = self.config.model(key)?;
        let id = if m.id == m.alias {
            String::new()
        } else {
            format!(" → {}", m.id)
        };
        Some(format!(
            "{}{}",
            m.context_window
                .map_or_else(|| "?".into(), |w| w.to_string()),
            id
        ))
    }
    pub fn model_info(&self) -> Option<String> {
        let (view, settings) = self.open.get(&self.current.number)?;
        let mut info = settings.model_info.clone();
        if let Ok((Some(window), _)) = view.session.context_status() {
            info.push_str(&format!("\nActive window: {window}"));
        }
        let effort = self
            .current_reasoning_effort()
            .map_or("provider default", |e| e.as_str());
        info.push_str(&format!("\nReasoning effort: {effort}"));
        Some(info)
    }
    pub fn update_models(&mut self, force: bool) -> &[String] {
        if let Some(config) = self.models.update(force) {
            self.config = Arc::new(config);
        }
        &self.models.snapshot.failed
    }
    /// Refresh globally managed connections between turns; existing sessions stay pinned.
    pub fn reload_connections(&mut self) -> Result<()> {
        self.config = Arc::new(self.models.reload(&self.directory)?);
        Ok(())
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

    /// Resolve a selection to a concrete model before accepting a queued message.
    pub fn resolve_turn_model(
        &self,
        model: Option<&str>,
        profile: Option<&str>,
        fallback: Option<&str>,
    ) -> Result<String> {
        let profile = profile
            .map(|name| self.config.agent_profile(name).ok_or("Unknown profile"))
            .transpose()?;
        let inherited =
            fallback.filter(|_| profile.is_some_and(|profile| profile.model().is_none()));
        let key = match model.or(inherited) {
            Some(key) => key.to_owned(),
            None => match profile.and_then(|profile| profile.model()).or_else(|| {
                self.config
                    .default_or_single_model()
                    .map(|(model, _)| model)
            }) {
                Some(model) => format!("{}/{}", model.provider_name, model.alias),
                None => fallback.ok_or("No default model")?.to_owned(),
            },
        };
        let (model, _) = self.config.model(&key).ok_or("Unknown selected model")?;
        self.models.snapshot.check_compatible(&self.config, model)?;
        Ok(key)
    }

    /// Apply captured settings together at an idle turn boundary. An absent
    /// override restores the configured model default (or the provider default).
    pub async fn change_turn_configuration_with_effort(
        &mut self,
        number: i64,
        model: &str,
        profile: Option<&str>,
        reasoning_effort: Option<agentor_protocol::ReasoningEffort>,
    ) -> Result<crate::SessionHandle> {
        let (view, cache) = self.open.get(&number).ok_or(crate::RuntimeError::Closed)?;
        if cache.choices.model.as_deref() == Some(model)
            && cache.choices.profile.as_deref() == profile
            && cache.choices.reasoning_effort == reasoning_effort
        {
            return Ok(view.session.clone());
        }
        let choices = Choices {
            model: Some(self.resolve_turn_model(Some(model), profile, None)?),
            profile: profile.map(str::to_owned),
            reasoning_effort,
            ..cache.choices.clone()
        };
        Ok(self.reconfigure(number, choices).await?.session)
    }

    async fn reconfigure(&mut self, number: i64, choices: Choices) -> Result<ConfiguredSession> {
        let (previous, cache) = self.open.get(&number).ok_or(crate::RuntimeError::Closed)?;
        let previous = previous.session.clone();
        let expected = cache.policy().clone();
        let entry = self
            .list()?
            .into_iter()
            .find(|entry| entry.number == number && entry.settings == expected.0)
            .ok_or("Session settings changed; reopen the session")?;
        let prepared = self.prepare(
            entry,
            Choices {
                mode: expected.1,
                ..choices
            },
        )?;
        let name = prepared
            .choices
            .model
            .as_deref()
            .ok_or("No selected model")?;
        let (model, _) = self.config.model(name).ok_or("Unknown selected model")?;
        self.models.snapshot.check_compatible(&self.config, model)?;
        let changed = prepared
            .view
            .session
            .adapt_model(&previous, model.vision)
            .await?;
        if previous.snapshot().phase != agentor_protocol::SessionPhase::Idle {
            let Prepared {
                mut entry,
                choices,
                view,
                model_info,
                ..
            } = prepared;
            let settings = choices.encode(self.catalog.mode_key.as_ref(), entry.id.as_str())?;
            let settings_cache = settings.clone();
            let database = self.catalog.database.clone();
            let key = self.catalog.key.clone();
            self.current = entry.clone();
            self.choices = choices.clone();
            let mut replacement = view.session.prepared_model()?;
            replacement.commit = Box::new(move |_| {
                entry.settings = settings;
                let mut store = agentor_storage::SessionStore::open(&database)
                    .map_err(|error| error.to_string())?;
                store
                    .update_session(&key, &mut entry, false)
                    .map_err(|error| error.to_string())?;
                Ok(())
            });
            previous.queue_model(replacement)?;
            if let Some((_, cache)) = self.open.get_mut(&number) {
                cache.choices = choices.clone();
                cache.model_info = model_info;
                *cache.policy() = (settings_cache, choices.mode);
            }
            return Ok(view);
        }
        self.publish(prepared, false, Some(changed))
    }

    /// Stage and validate the conversation before committing. Dropping cancels the switch.
    pub async fn change_model(&mut self, model: Option<&str>) -> Result<ConfiguredSession> {
        let view = self
            .reconfigure(
                self.current.number,
                Choices {
                    model: model.map(str::to_owned),
                    reasoning_effort: self
                        .choices
                        .reasoning_effort
                        .filter(|_| self.model() == model),
                    ..self.choices.clone()
                },
            )
            .await?;
        if let Some(model) = self.model() {
            self.remember_model_selection(model);
        }
        Ok(view)
    }

    /// Remember an explicit, already validated model choice for new sessions in
    /// this catalog without changing any live or saved conversation settings.
    pub fn remember_model_selection(&self, model: &str) {
        self.save_preferences(Some(model), None);
    }

    pub async fn change_profile(&mut self, profile: Option<&str>) -> Result<ConfiguredSession> {
        self.reconfigure(
            self.current.number,
            Choices {
                profile: profile.map(str::to_owned),
                model: None,
                reasoning_effort: None,
                ..self.choices.clone()
            },
        )
        .await
    }
    /// Grant trust after explicit operator confirmation for this live conversation only.
    /// A stored refusal cannot be overridden. Never persist this in session settings.
    pub fn trust_session(&mut self) -> Result<()> {
        let (view, _) = self
            .open
            .get(&self.current.number)
            .ok_or(crate::RuntimeError::Closed)?;
        view.session
            .trust_session(&self.project_instructions, || Ok(()))?;
        Ok(())
    }

    /// True when trust applies to the project rather than just the selected conversation.
    pub fn workspace_trusted(&self) -> bool {
        self.policy.workspace_trust() == crate::WorkspaceTrust::Trusted
    }

    /// Persist a confirmed grant in the launcher's trust store under the idle session lock.
    pub fn trust_workspace(&mut self, database: &std::path::Path) -> Result<()> {
        let root = crate::WorkspaceRoot::new(&self.directory)?;
        if root.as_path() != self.directory {
            return Err("Workspace root changed; reopen the project.".into());
        }
        let (view, _) = self
            .open
            .get(&self.current.number)
            .ok_or(crate::RuntimeError::Closed)?;
        view.session.trust_session(&self.project_instructions, || {
            if let Some(parent) = database.parent().filter(|p| !p.as_os_str().is_empty()) {
                std::fs::create_dir_all(parent)
                    .map_err(|e| crate::RuntimeError::Persistence(e.to_string()))?;
            }
            if !agentor_storage::WorkspaceTrustStore::grant(database, &root)
                .map_err(|e| crate::RuntimeError::Persistence(e.to_string()))?
            {
                return Err(crate::RuntimeError::UntrustedWorkspace);
            }
            Ok(())
        })?;
        self.policy = self
            .policy
            .with_workspace_trust(crate::WorkspaceTrust::Trusted);
        Ok(())
    }

    /// Automatic workers require launch authorization; coding also needs the local journal.
    pub fn automatic_delegation(&self) -> bool {
        self.delegation
    }

    pub fn project_journal(&self) -> bool {
        self.catalog.mode_key.is_some()
    }

    pub fn mode(&self) -> PermissionMode {
        self.open
            .get(&self.current.number)
            .map_or(self.choices.mode, |(_, cache)| cache.policy().1)
    }

    /// Submit against the current model/profile and persist the selected mode only
    /// when the new turn starts, so a paused turn reopens with its own policy.
    pub fn submit_with_mode(
        &self,
        command: agentor_protocol::SessionCommand,
        mode: Option<PermissionMode>,
        progress: impl for<'a> FnMut(agentor_protocol::Progress<'a>) -> std::io::Result<()>
        + Send
        + 'static,
    ) -> Result<crate::RunningTurn> {
        self.submit_for_session(self.current.number, command, mode, progress)
    }

    /// Submit to an open conversation without changing project focus.
    pub fn submit_for_session(
        &self,
        number: i64,
        command: agentor_protocol::SessionCommand,
        mode: Option<PermissionMode>,
        progress: impl for<'a> FnMut(agentor_protocol::Progress<'a>) -> std::io::Result<()>
        + Send
        + 'static,
    ) -> Result<crate::RunningTurn> {
        self.submit_for_session_inner(number, command, mode, false, progress)
    }

    /// Desktop submission that can be resumed at a saved model boundary.
    pub fn submit_recoverable_for_session(
        &self,
        number: i64,
        command: agentor_protocol::SessionCommand,
        mode: Option<PermissionMode>,
        progress: impl for<'a> FnMut(agentor_protocol::Progress<'a>) -> std::io::Result<()>
        + Send
        + 'static,
    ) -> Result<crate::RunningTurn> {
        self.submit_for_session_inner(number, command, mode, true, progress)
    }

    fn submit_for_session_inner(
        &self,
        number: i64,
        command: agentor_protocol::SessionCommand,
        mode: Option<PermissionMode>,
        recoverable: bool,
        progress: impl for<'a> FnMut(agentor_protocol::Progress<'a>) -> std::io::Result<()>
        + Send
        + 'static,
    ) -> Result<crate::RunningTurn> {
        let (view, cache) = self.open.get(&number).ok_or(crate::RuntimeError::Closed)?;
        let session = &view.session;
        let mode = mode
            .map(|mode| -> Result<_> {
                let id = session
                    .snapshot()
                    .session_id
                    .clone()
                    .ok_or(crate::RuntimeError::Closed)?;
                let encoded = Choices {
                    mode,
                    ..cache.choices.clone()
                }
                .encode(self.catalog.mode_key.as_ref(), id.as_str())?;
                let database = self.catalog.database.clone();
                let key = self.catalog.key.clone();
                let cache = cache.policy.clone();
                let save = move || {
                    let save = || -> Result<()> {
                        let mut store = SessionStore::open(&database)?;
                        let mut entry = store
                            .catalog(&key)?
                            .into_iter()
                            .find(|entry| entry.number == number && entry.id.as_str() == id)
                            .ok_or("Session no longer exists")?;
                        let mut cached = cache
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        if entry.settings != cached.0 {
                            return Err("Session settings changed; reopen the session".into());
                        }
                        entry.settings.clone_from(&encoded);
                        store.update_session(&key, &mut entry, false)?;
                        *cached = (encoded, mode);
                        Ok(())
                    };
                    save().map_err(|error| crate::RuntimeError::Persistence(error.to_string()))
                };
                Ok((
                    mode,
                    Box::new(save)
                        as Box<dyn FnOnce() -> std::result::Result<(), crate::RuntimeError> + Send>,
                ))
            })
            .transpose()?;
        Ok(session.submit_mode(command, mode, recoverable, progress)?)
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
        self.save_preferences(None, Some(mode));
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
                *settings.policy() = (e.settings.clone(), mode);
            }
            self.current = e;
        }
        self.choices = choices;
        Ok(())
    }

    /// Change stamp for polling the catalog on this open session manager.
    pub fn catalog_stamp(&self) -> Result<(i64, u64)> {
        Ok(self.catalog.store.catalog_stamp()?)
    }

    pub fn list(&self) -> Result<Vec<SessionEntry>> {
        let c = &self.catalog;
        Ok(c.store.catalog(&c.key)?)
    }
    /// Load the latest saved dialogue or continue backwards within the same
    /// saved generation. This does not include unpersisted live messages.
    pub fn saved_dialogue_page(
        &self,
        number: i64,
        before: Option<&DialogueCursor>,
        limit: usize,
    ) -> std::result::Result<SavedDialoguePage, SessionReadError> {
        self.read_saved_dialogue(
            number,
            before.map_or(DialoguePageStart::Latest, DialoguePageStart::Older),
            limit,
        )
    }

    /// Start a fresh saved dialogue read ending before a zero-based visible
    /// ordinal. Ordinals beyond the saved total are clamped to that total.
    pub fn saved_dialogue_before(
        &self,
        number: i64,
        before: usize,
        limit: usize,
    ) -> std::result::Result<SavedDialoguePage, SessionReadError> {
        self.read_saved_dialogue(number, DialoguePageStart::Before(before), limit)
    }

    fn read_saved_dialogue(
        &self,
        number: i64,
        start: DialoguePageStart<'_>,
        limit: usize,
    ) -> std::result::Result<SavedDialoguePage, SessionReadError> {
        let root = self.saved_dialogue_root()?;
        let c = &self.catalog;
        Journal::dialogue_page(&c.store, &c.database, &root, &c.key, number, start, limit)
    }

    /// Preview a closed conversation without opening a live session or changing focus.
    /// `None` means the caller should use the normal live open path. Errors can
    /// also fall back to live open, which performs its own restore validation.
    pub fn preview_saved_dialogue(
        &self,
        number: i64,
        limit: usize,
    ) -> Result<Option<SavedDialoguePage>> {
        if self.open.contains_key(&number) {
            return Ok(None);
        }
        let root = self.saved_dialogue_root()?;
        let c = &self.catalog;
        Ok(Journal::preview_dialogue(
            &c.store,
            &c.database,
            &root,
            &c.key,
            number,
            limit,
        )?)
    }

    fn saved_dialogue_root(&self) -> std::result::Result<crate::WorkspaceRoot, SessionReadError> {
        crate::WorkspaceRoot::new(&self.directory)
            .ok()
            .filter(|root| root.as_path() == self.directory)
            .ok_or(SessionReadError::WorkspaceMismatch)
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
            && {
                let policy = settings.policy();
                // A removed user key invalidates elevated modes even for unchanged metadata.
                policy.0 == e.settings && policy.1 == choices.mode
            }
            && view.session.snapshot().session_id.as_deref() == Some(e.id.as_str())
        {
            if self.workspace_trusted()
                && view
                    .session
                    .permission_policy()
                    .is_ok_and(|p| p.workspace_trust() == crate::WorkspaceTrust::Undecided)
            {
                view.session
                    .trust_session(&self.project_instructions, || Ok(()))?;
            }
            let catalog = &mut self.catalog;
            catalog.store.update_session(&catalog.key, &mut e, true)?;
            self.current = e;
            self.choices = choices;
            return Ok(view);
        }
        self.activate(e, choices, true)
    }
    pub fn fork_at(&mut self, source: i64, index: usize) -> Result<ConfiguredSession> {
        if self.current.number != source {
            return Err("Session changed".into());
        }
        let title = format!("Fork #{source} · {}", index + 1);
        let c = &mut self.catalog;
        let entry = c.store.create_session_with_history(
            &c.key,
            &title,
            Some(&self.current.id),
            |payload| crate::journal::fork_at(payload, index).map(Some),
        )?;
        let number = entry.number;
        let result = self.activate(entry, self.choices.clone(), true);
        if result.is_err() {
            self.delete(number)?;
        }
        result
    }

    pub fn create(&mut self, title: &str, fork: bool) -> Result<ConfiguredSession> {
        let choices = if fork {
            self.choices.clone()
        } else {
            self.catalog
                .new_choices(&self.config, self.choices.clone())?
        };
        let source = fork.then_some(&self.current.id);
        let c = &mut self.catalog;
        let e =
            c.store
                .create_session_checked(&c.key, title, source, crate::journal::validate_fork)?;
        let number = e.number;
        let result = self.activate(e, choices, true);
        if result.is_err() {
            self.delete(number)?;
        }
        result
    }
    pub fn rename(&mut self, title: &str) -> Result<()> {
        self.rename_number(self.current.number, title)
    }

    /// Rename a catalogue entry without activating it or interrupting its work.
    pub fn rename_number(&mut self, number: i64, title: &str) -> Result<()> {
        let mut entry = self
            .list()?
            .into_iter()
            .find(|entry| entry.number == number)
            .ok_or("Session no longer exists")?;
        entry.title = title.into();
        let c = &mut self.catalog;
        c.store.rename_session(&c.key, &mut entry)?;
        if self.current.number == number {
            self.current = entry;
        }
        Ok(())
    }
    /// After explicit confirmation, stop only this session's work. Keep the
    /// existing delete guards for unsaved workflows and concurrent writers.
    pub async fn delete_confirmed(&mut self, number: i64) -> Result<Option<crate::SessionHandle>> {
        let entries = self.list()?;
        let index = entries
            .iter()
            .position(|e| e.number == number)
            .ok_or("Session no longer exists")?;
        if let Some((view, _)) = self.open.get(&number) {
            let session = &view.session;
            let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
            loop {
                let mut pending = false;
                for task in session
                    .list_tasks()?
                    .into_iter()
                    .rev()
                    .filter(|t| t.finished_at.is_none())
                {
                    session.cancel_task(task.key)?;
                    pending = true;
                }
                if !pending {
                    break;
                }
                if tokio::time::Instant::now() >= deadline {
                    return Err("Work is still stopping. The session was not deleted.".into());
                }
                tokio::time::sleep(std::time::Duration::from_millis(25)).await;
            }
            session.check_replaceable()?;
            let team = session.coordination();
            if team.team().exists() {
                for agent in team.list()? {
                    team.close(&agent.member.instance_id)?;
                }
            }
        }
        if self.current.number != number {
            self.delete(number)?;
            return Ok(None);
        }
        let next = entries
            .get(index + 1)
            .or_else(|| index.checked_sub(1).and_then(|i| entries.get(i)));
        let replacement = match next {
            Some(entry) => self.switch(entry.number)?,
            None => self.create("", false)?,
        };
        if let Err(error) = self.delete(number) {
            self.switch(number)?;
            return Err(error);
        }
        Ok(Some(replacement.session))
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
