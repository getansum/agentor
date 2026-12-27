//! Interactive session selection. Credentials, initial trust, hooks and service
//! connections come from the launch. Temporary trust belongs to a live conversation.
use std::{collections::HashMap, error::Error, path::PathBuf, sync::Arc};

use agentor_config::Config;
use agentor_protocol::ModelSource;
use agentor_storage::{Seq, SessionEntry, SessionPreferences, TitleSource};
use serde::{Deserialize, Serialize};

use crate::{
    BootstrapOptions, PermissionMode, PermissionPolicy, Runtime,
    application::{ConfiguredSession, OpenError, ProjectHosts, SessionServices},
    bootstrap_configured,
    project_data::{self, ModeKey},
    session_store::SessionCatalog,
    settings::{NewModel, ProjectSettings},
};

mod desktop_queue;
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
    /// Why `model` was selected. Absent for a conversation saved before the
    /// reason was recorded: then it is reported as unknown, never guessed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    model_source: Option<ModelSource>,
    /// The revision of the project setting that gave `model` to this
    /// conversation; present only while the setting is its reason.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    setting_revision: Option<u64>,
    profile: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    reasoning_effort: Option<agentor_protocol::ReasoningEffort>,
}

impl Choices {
    /// The settings of a conversation nobody has configured yet.
    fn initial() -> Self {
        Self {
            mode: INITIAL_MODE,
            mode_tag: None,
            model: None,
            model_source: None,
            setting_revision: None,
            profile: None,
            reasoning_effort: None,
        }
    }

    /// Leaves the model to be resolved again.
    fn forget_model(&mut self) {
        self.model = None;
        self.model_source = None;
        self.reasoning_effort = None;
    }

    fn encode(&self, key: Option<&ModeKey>, id: &str) -> Result<serde_json::Value> {
        let mut saved = self.clone();
        saved.setting_revision = saved
            .setting_revision
            .filter(|_| saved.model_source == Some(ModelSource::Project));
        saved.mode_tag = match key {
            Some(key) if self.mode != PermissionMode::ReadOnly => {
                key.tag(id, &format!("{:?}", self.mode), true)?
            }
            _ => None,
        };
        Ok(serde_json::to_value(&saved)?)
    }
    fn decode(
        config: &Config,
        settings: serde_json::Value,
        id: &str,
        key: Option<&ModeKey>,
    ) -> Result<Self> {
        let mut choices: Self = serde_json::from_value(settings)?;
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
        if choices.model.is_none() {
            choices.model_source = None;
            choices.setting_revision = None;
        }
        Ok(choices)
    }
}

fn read_only() -> PermissionMode {
    PermissionMode::ReadOnly
}

const INITIAL_MODE: PermissionMode = PermissionMode::ReadWrite;

struct Catalog {
    mode_key: Option<ModeKey>,
    sessions: SessionCatalog,
}

impl Catalog {
    fn restore(&self, config: &Config, entry: &SessionEntry) -> Result<Choices> {
        match &entry.settings {
            Some((_, settings)) => Choices::decode(
                config,
                settings.clone(),
                entry.id.as_str(),
                self.mode_key.as_ref(),
            ),
            None => Ok(Choices::initial()),
        }
    }

    /// The settings of a new conversation started from `fallback`. Fails when
    /// the project's default model wins but cannot be used.
    fn new_choices(
        &self,
        config: &Config,
        settings: &ProjectSettings,
        mut fallback: Choices,
    ) -> Result<Choices> {
        fallback.reasoning_effort = None;
        fallback.setting_revision = None;
        if fallback.model_source == Some(ModelSource::Project) {
            // The setting is read again, not carried over: it may be gone.
            fallback.forget_model();
        }
        let SessionPreferences { model, mode } = self.sessions.preferences()?;
        if !apply_default_model(settings, &mut fallback)?
            && let Some(model) = model
        {
            fallback.model = config.model(&model).map(|_| model);
            // The last model selected by hand in this Git area.
            fallback.model_source = fallback.model.as_ref().map(|_| ModelSource::Default);
        }
        fallback.mode = self.preferred_mode(config, mode.as_deref())?;
        Ok(fallback)
    }

    fn preferred_mode(&self, config: &Config, saved: Option<&str>) -> Result<PermissionMode> {
        let Some(settings) = saved else {
            return Ok(INITIAL_MODE);
        };
        // Empty IDs aren't valid session IDs: session tags cannot authorize defaults.
        Ok(
            Choices::decode(config, settings.parse()?, "", self.mode_key.as_ref())
                .map_or(PermissionMode::ReadOnly, |choices| choices.mode),
        )
    }

    fn remember(&self, model: Option<&str>, mode: Option<PermissionMode>) -> Result<()> {
        let settings = mode
            .map(|mode| {
                Choices {
                    mode,
                    ..Choices::initial()
                }
                .encode(self.mode_key.as_ref(), "")
            })
            .transpose()?;
        Ok(self.sessions.remember(&SessionPreferences {
            model: model.map(str::to_owned),
            mode: settings.map(|settings| settings.to_string()),
        })?)
    }

    fn entry(&self, number: i64) -> Result<SessionEntry> {
        Ok(self
            .sessions
            .entry(number)?
            .ok_or("Session no longer exists")?)
    }
}

/// Gives a new conversation the model its profile or the project setting
/// names. `false` when neither does.
fn apply_default_model(settings: &ProjectSettings, choices: &mut Choices) -> Result<bool> {
    match settings.new_model(choices.profile.as_deref())? {
        // The bootstrap takes the model from the profile, with that reason.
        NewModel::Profile(_) => choices.forget_model(),
        NewModel::Project { model, revision } => {
            choices.model = Some(model);
            choices.model_source = Some(ModelSource::Project);
            choices.setting_revision = Some(revision);
        }
        NewModel::Ordinary => return Ok(false),
    }
    Ok(true)
}

/// A title the user left blank is taken from the conversation later.
fn title_source(title: &str) -> TitleSource<'_> {
    if title.trim().is_empty() {
        TitleSource::Automatic(None)
    } else {
        TitleSource::User(title)
    }
}

/// Controls the foreground session. Prepare a replacement before changing focus,
/// so a failed provider or session restore leaves the previous session usable.
pub struct InteractiveSessions {
    runtime: Runtime,
    // Changing focus must not drop the task service.
    open: HashMap<i64, (ConfiguredSession, CachedSettings)>,
    directory: PathBuf,
    launch_directory: PathBuf,
    home: Option<PathBuf>,
    project_instructions: Arc<crate::instructions::WorkspaceInstructions>,
    config: Arc<Config>,
    models: crate::model_catalog::Catalog,
    settings: Arc<ProjectSettings>,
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
    policy: Arc<std::sync::Mutex<SavedPolicy>>,
    model_info: String,
}

/// The saved settings this client last read or wrote, with their version, and
/// the mode among them. A version saved since by another client is a conflict.
#[derive(Clone)]
struct SavedPolicy {
    settings: Option<(Seq, serde_json::Value)>,
    mode: PermissionMode,
}

impl CachedSettings {
    fn policy(&self) -> std::sync::MutexGuard<'_, SavedPolicy> {
        lock(&self.policy)
    }
}

fn lock(policy: &std::sync::Mutex<SavedPolicy>) -> std::sync::MutexGuard<'_, SavedPolicy> {
    policy
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Saves settings from a running turn, where the entry of the manager is out of
/// reach: they replace exactly the version the manager knows.
fn save_known(
    sessions: &SessionCatalog,
    number: i64,
    policy: &std::sync::Mutex<SavedPolicy>,
    mode: Option<PermissionMode>,
    encode: impl FnOnce(PermissionMode, &SessionEntry) -> std::result::Result<serde_json::Value, String>,
) -> std::result::Result<(), String> {
    let mut known = lock(policy);
    let mode = mode.unwrap_or(known.mode);
    let entry = sessions
        .entry(number)
        .map_err(|error| error.to_string())?
        .filter(|entry| entry.settings == known.settings)
        .ok_or("Session settings changed; reopen the session")?;
    let settings = encode(mode, &entry)?;
    let saved = sessions
        .save_settings(&entry, &settings)
        .map_err(|error| error.to_string())?;
    *known = SavedPolicy {
        settings: saved.settings,
        mode,
    };
    Ok(())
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
        if selection != LaunchSession::Default && services.session.is_some() {
            return Err("Session selection cannot be combined with --session".into());
        }
        if delegation {
            agentor_team::coordination::authorize_automatic(options.policy)?;
        }
        let config_path = options.config_path.map(|path| options.directory.join(path));
        let config = match &config_path {
            Some(path) => Config::load(path)?,
            None => Config::discover(options.home, options.directory)?,
        };
        let root = project_data::workspace(options.directory, services.session.is_some())?;
        let project_instructions = crate::instructions::WorkspaceInstructions::load(
            &config,
            root.as_path(),
            options.directory,
            options.home,
            config_path.as_deref(),
        )?;
        let implicit_memory = services.session.is_none() && services.memory.is_none();
        let runtime = Runtime::default();
        if let Some(environment) = &services.environment {
            runtime.ensure_environment(environment, false);
        }
        let mode_key = match &services.session {
            Some(_) => None,
            None => Some(project_data::attach_project(
                &root,
                options.home,
                &mut services,
            )?),
        };
        let catalog = Catalog {
            mode_key,
            sessions: SessionCatalog::open(
                runtime.environment().ok_or(OpenError::NoEnvironment)?,
                &root,
                project_data::git_context(&root)?,
            )?,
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
                .sessions
                .entry(number)?
                .ok_or_else(|| format!("Unknown session #{number}. Run 'agentor sessions'.").into())
        };
        let (entry, title) = match &selection {
            LaunchSession::Default => (
                Some(match &services.session {
                    Some(id) => catalog.sessions.named(id)?,
                    None => catalog.sessions.selected_or_new()?,
                }),
                None,
            ),
            LaunchSession::New(title) => (None, Some(title)),
            LaunchSession::Last => (
                Some(
                    catalog
                        .sessions
                        .selected()?
                        .ok_or("No previously selected session. Run 'agentor new'.")?,
                ),
                None,
            ),
            LaunchSession::Resume(number) => (Some(lookup(*number)?), None),
            // Desktop focus knows both the display number and the session name.
            LaunchSession::Restore { number, id } => {
                let entry = lookup(*number)?;
                if !id.is_empty() && entry.id.as_str() != id {
                    return Err(format!("Saved session #{number} no longer matches {id}.").into());
                }
                (Some(entry), None)
            }
            LaunchSession::Fork { number, title } => (Some(lookup(*number)?), Some(title)),
        };
        let models = crate::model_catalog::Catalog::open(config, options.home);
        let config = Arc::new(models.config());
        let settings = Arc::new(ProjectSettings::new(
            catalog.sessions.clone(),
            Arc::clone(&config),
            &models,
        ));
        let mut choices = match &entry {
            Some(entry) => catalog.restore(&config, entry)?,
            None => Choices::initial(),
        };
        let mut picked = false;
        if let Some(name) = options.profile {
            choices.profile = Some(name.into());
            if config
                .agent_profile(name)
                .is_none_or(|profile| profile.model().is_some())
            {
                choices.forget_model();
            }
        }
        match &entry {
            None => choices = catalog.new_choices(&config, &settings, choices)?,
            // Created by this launch or never opened: it has no model yet.
            Some(entry) if entry.settings.is_none() => {
                let prefs = catalog.sessions.preferences()?;
                choices.mode = catalog.preferred_mode(&config, prefs.mode.as_deref())?;
                apply_default_model(&settings, &mut choices)?;
            }
            Some(_) => {}
        }
        if let Some(mode) = mode {
            choices.mode = mode;
        }
        let needs_model = choices.profile.as_deref().is_none_or(|name| {
            config
                .agent_profile(name)
                .is_some_and(|profile| profile.model().is_none())
        });
        if choices.model.is_none() && needs_model && config.default_model().is_none() {
            let recent = catalog
                .sessions
                .list()?
                .into_iter()
                .filter_map(|e| {
                    let model = serde_json::from_value::<Choices>(e.settings?.1)
                        .ok()?
                        .model?;
                    config
                        .model(&model)
                        .map(|_| ((e.last_active, e.number), model))
                })
                .max_by_key(|(order, _)| *order)
                .map(|(_, key)| key);
            let keys: Vec<_> = config.models().map(str::to_owned).collect();
            let (key, source) = match (recent, keys.as_slice()) {
                // The model of the most recently active conversation.
                (Some(key), _) => (key, ModelSource::Inherited),
                (_, []) => {
                    let failed = models.snapshot.failed.join(", ");
                    return Err(format!("No available models. Check GET /models or configure an alias. Failed providers: {failed}").into());
                }
                (_, [only]) => (only.clone(), ModelSource::Default),
                _ => {
                    picked = true;
                    let key = pick(&keys)?
                        .and_then(|i| keys.get(i).cloned())
                        .ok_or_else(|| crate::SetupError::ModelRequired(keys.join(", ")))?;
                    (key, ModelSource::Explicit)
                }
            };
            choices.model = Some(key);
            choices.model_source = Some(source);
        }
        let created = title.is_some();
        let entry = match (title, entry) {
            (Some(title), Some(source)) => {
                catalog.sessions.fork(&source, title_source(title), None)?
            }
            (Some(title), None) => catalog.sessions.create(title_source(title), &[])?,
            (None, entry) => entry.ok_or("No session selected")?,
        };
        let mut sessions = Self {
            runtime,
            open: HashMap::new(),
            directory: root.as_path().to_owned(),
            launch_directory: options.directory.canonicalize()?,
            home: options.home.map(ToOwned::to_owned),
            project_instructions: project_instructions.into(),
            config,
            models,
            settings,
            services,
            policy: options.policy,
            catalog,
            current: entry.clone(),
            choices: choices.clone(),
            delegation,
        };
        let view = match sessions.activate(entry.clone(), choices, select) {
            Ok(view) => view,
            Err(error) => {
                if created {
                    sessions.catalog.sessions.remove(&entry)?;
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
            .map(|(view, _)| view.session.state().revision);
        if let Some((previous, _)) = self.open.get(&number) {
            previous.session.check_replaceable()?;
        }
        // Only a live view of this same conversation may carry a temporary grant.
        let base = match self.open.get(&number) {
            Some((view, _))
                if view.session.state().session_id.as_deref() == Some(entry.id.as_str()) =>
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
            // The same conversation keeps its model, and the reason for it.
            if let Some((_, cache)) = self.open.get(&number) {
                choices.model.clone_from(&cache.choices.model);
                choices.model_source = cache.choices.model_source;
            }
        }
        if choices.model.is_none()
            && agent.and_then(|profile| profile.model()).is_none()
            && self.config.default_model().is_none()
        {
            // Another conversation's model, or the only one configured.
            (choices.model, choices.model_source) = match self.choices.model.clone() {
                Some(key) => (Some(key), Some(ModelSource::Inherited)),
                None => {
                    let only = self
                        .config
                        .models()
                        .next()
                        .filter(|_| self.config.models().count() == 1)
                        .map(str::to_owned);
                    let source = only.as_ref().map(|_| ModelSource::Default);
                    (only, source)
                }
            };
        }
        let mut setup = bootstrap_configured(
            &self.directory,
            &self.config,
            profile,
            policy,
            choices
                .model
                .as_deref()
                .map(|key| (key, choices.model_source.unwrap_or_default())),
            &self.project_instructions,
        )?;
        setup.skill_directory = Some(self.launch_directory.clone());
        if choices.model.is_none() {
            // The bootstrap resolved the model from the profile or the default.
            choices.model_source = Some(setup.origin.model.source);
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
        // Only models that work over this connection may be proposed.
        setup.origin.connection_models.retain(|key| {
            self.config.model(key).is_some_and(|(model, _)| {
                self.models
                    .snapshot
                    .check_compatible(&self.config, model)
                    .is_ok()
            })
        });
        let mut services = self.services.clone();
        services.session = Some(entry.id.clone());
        let previous = self.open.get(&number).map(|(view, _)| &view.session);
        let runtime = previous.map_or_else(
            || self.runtime.conversation_scope(),
            |session| session.runtime().foreground_scope(),
        );
        let delegation = self.delegation.then(|| {
            Arc::new(crate::team_host::RuntimeDelegation {
                project_services: self.project_services(),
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
            ProjectHosts {
                delegation,
                settings: Some(
                    Arc::clone(&self.settings) as Arc<dyn agentor_tools_host::HostSettings>
                ),
            },
        )?;
        // Keep the provider id inside the session; show the user's configuration
        // key instead of a canonical `gpt://...` URI in the client status line.
        view.model = model.clone();
        view.session
            .set_prepare_once(self.prepare_once(choices.profile.clone()))?;
        Ok(Prepared {
            entry,
            choices,
            revision,
            view,
            model_info,
        })
    }

    /// Prepares a model for one message under the profile of the conversation.
    /// The reasoning effort is the model's own default: the conversation's
    /// setting was chosen for another model.
    fn prepare_once(&self, profile: Option<String>) -> crate::runtime::next_model::PrepareOnce {
        let directory = self.directory.clone();
        let config = Arc::clone(&self.config);
        let instructions = Arc::clone(&self.project_instructions);
        Arc::new(move |key, policy| {
            let vision = config
                .model(key)
                .ok_or("the model is no longer configured")?
                .0
                .vision;
            let setup = bootstrap_configured(
                &directory,
                &config,
                profile.as_deref(),
                policy,
                Some((key, ModelSource::Once)),
                &instructions,
            )
            .map_err(|error| error.to_string())?;
            Ok(crate::runtime::next_model::OnceModel {
                session: setup.session,
                provider: setup.provider,
                editing: setup.editing,
                origin: setup.origin,
                vision,
            })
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
            let Catalog { mode_key, sessions } = &self.catalog;
            let settings = choices.encode(mode_key.as_ref(), entry.id.as_str())?;
            if let Some(changed) = adapted {
                entry = view
                    .session
                    .commit_model(changed, sessions, &entry, &settings)?;
            } else if entry.settings.as_ref().map(|(_, saved)| saved) != Some(&settings) {
                entry = sessions.save_settings(&entry, &settings)?;
            }
            if select {
                entry = sessions.select(&entry)?;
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
                    if Some(previous.session.state().revision) != revision {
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
                    policy: Arc::new(std::sync::Mutex::new(SavedPolicy {
                        settings: entry.settings.clone(),
                        mode: choices.mode,
                    })),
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
    pub fn update_models(&mut self) {
        if let Some(config) = self.models.update() {
            self.apply_model_catalog(config);
        }
    }

    pub(crate) async fn refresh_models(&mut self) -> (usize, Vec<String>) {
        let config = self.models.refresh().await;
        self.apply_model_catalog(config);
        (self.models().count(), self.models.snapshot.failed.clone())
    }

    fn apply_model_catalog(&mut self, config: Config) {
        self.config = Arc::new(config);
        self.settings.update(Arc::clone(&self.config), &self.models);
    }
    /// Refresh globally managed connections between turns; existing sessions stay pinned.
    pub fn reload_connections(&mut self) -> Result<()> {
        self.config = Arc::new(self.models.reload(&self.directory)?);
        self.settings.update(Arc::clone(&self.config), &self.models);
        Ok(())
    }
    pub fn profiles(&self) -> impl Iterator<Item = &str> {
        self.config.agent_profiles().map(|(name, _)| name)
    }
    pub fn current(&self) -> &SessionEntry {
        &self.current
    }

    /// Already open conversations other than the foreground one. Does not restore
    /// closed sessions or change focus. Refresh this list after a focus change.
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

    /// Why the current conversation runs on its model.
    pub fn model_source(&self) -> ModelSource {
        self.choices.model_source.unwrap_or_default()
    }

    /// Resolve a selection to a concrete model before accepting a queued
    /// message, with the reason that decided it: the explicit `model`, the
    /// profile's model, the configured default, or `fallback` — the model
    /// carried over when nothing else names one.
    pub fn resolve_turn_model(
        &self,
        model: Option<&str>,
        profile: Option<&str>,
        fallback: Option<&str>,
    ) -> Result<(String, ModelSource)> {
        let profile = profile
            .map(|name| self.config.agent_profile(name).ok_or("Unknown profile"))
            .transpose()?;
        let inherited =
            fallback.filter(|_| profile.is_some_and(|profile| profile.model().is_none()));
        let (key, source) = if let Some(key) = model {
            (key.to_owned(), ModelSource::Explicit)
        } else if let Some(key) = inherited {
            (key.to_owned(), ModelSource::Inherited)
        } else if let Some(model) = profile.and_then(|profile| profile.model()) {
            (crate::situation::model_key(model), ModelSource::Profile)
        } else if let Some((model, _)) = self.config.default_or_single_model() {
            (crate::situation::model_key(model), ModelSource::Default)
        } else {
            (
                fallback.ok_or("No default model")?.to_owned(),
                ModelSource::Inherited,
            )
        };
        let (model, _) = self.config.model(&key).ok_or("Unknown selected model")?;
        self.models.snapshot.check_compatible(&self.config, model)?;
        Ok((key, source))
    }

    /// Apply captured settings together at an idle turn boundary. An absent
    /// override restores the configured model default (or the provider default).
    /// `source` is the reason [`Self::resolve_turn_model`] gave for `model`.
    pub async fn change_turn_configuration_with_effort(
        &mut self,
        number: i64,
        (model, source): (&str, ModelSource),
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
        let (model, _) = self.resolve_turn_model(Some(model), profile, None)?;
        let choices = Choices {
            model: Some(model),
            model_source: Some(source),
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
            .find(|entry| entry.number == number && entry.settings == expected.settings)
            .ok_or("Session settings changed; reopen the session")?;
        let prepared = self.prepare(
            entry,
            Choices {
                mode: expected.mode,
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
        if previous.state().phase != agentor_protocol::SessionPhase::Idle {
            let Prepared {
                entry,
                choices,
                view,
                model_info,
                ..
            } = prepared;
            let sessions = self.catalog.sessions.clone();
            let mode_key = self.catalog.mode_key.clone();
            let model_choices = choices.clone();
            self.current = entry;
            self.choices = choices.clone();
            let mut replacement = view.session.prepared_model()?;
            let (_, cache) = self
                .open
                .get_mut(&number)
                .ok_or(crate::RuntimeError::Closed)?;
            let policy = Arc::clone(&cache.policy);
            replacement.commit = Box::new(move |_| {
                save_known(&sessions, number, &policy, None, |mode, entry| {
                    Choices {
                        mode,
                        ..model_choices
                    }
                    .encode(mode_key.as_ref(), entry.id.as_str())
                    .map_err(|error| error.to_string())
                })
            });
            previous.queue_model(replacement)?;
            cache.choices = choices;
            cache.model_info = model_info;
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
                    model_source: model.map(|_| ModelSource::Explicit),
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
                model_source: None,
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

    /// Automatic workers require launch authorization; coding also needs the project's own data.
    pub fn automatic_delegation(&self) -> bool {
        self.delegation
    }

    pub fn project_services(&self) -> bool {
        self.catalog.mode_key.is_some()
    }

    pub fn mode(&self) -> PermissionMode {
        self.open
            .get(&self.current.number)
            .map_or(self.choices.mode, |(_, cache)| cache.policy().mode)
    }

    /// Submit against the current model/profile and persist the selected mode only
    /// when the new turn starts, so a paused turn reopens with its own policy.
    pub fn submit_with_mode(
        &self,
        command: agentor_protocol::SessionCommand,
        mode: Option<PermissionMode>,
    ) -> Result<crate::RunningTurn> {
        self.submit_for_session(self.current.number, command, mode)
    }

    /// Submit to an open conversation without changing project focus.
    pub fn submit_for_session(
        &self,
        number: i64,
        command: agentor_protocol::SessionCommand,
        mode: Option<PermissionMode>,
    ) -> Result<crate::RunningTurn> {
        self.submit_for_session_inner(number, command, mode, false)
    }

    /// Desktop submission that can be resumed at a saved model boundary.
    pub fn submit_recoverable_for_session(
        &self,
        number: i64,
        command: agentor_protocol::SessionCommand,
        mode: Option<PermissionMode>,
    ) -> Result<crate::RunningTurn> {
        self.submit_for_session_inner(number, command, mode, true)
    }

    fn submit_for_session_inner(
        &self,
        number: i64,
        command: agentor_protocol::SessionCommand,
        mode: Option<PermissionMode>,
        recoverable: bool,
    ) -> Result<crate::RunningTurn> {
        let (view, cache) = self.open.get(&number).ok_or(crate::RuntimeError::Closed)?;
        let session = &view.session;
        let mode = mode
            .map(|mode| -> Result<_> {
                let id = session
                    .state()
                    .session_id
                    .clone()
                    .ok_or(crate::RuntimeError::Closed)?;
                let encoded = Choices {
                    mode,
                    ..cache.choices.clone()
                }
                .encode(self.catalog.mode_key.as_ref(), id.as_str())?;
                let sessions = self.catalog.sessions.clone();
                let policy = Arc::clone(&cache.policy);
                let save = move || {
                    save_known(&sessions, number, &policy, Some(mode), |_, _| Ok(encoded))
                        .map_err(crate::RuntimeError::Persistence)
                };
                Ok((
                    mode,
                    Box::new(save)
                        as Box<dyn FnOnce() -> std::result::Result<(), crate::RuntimeError> + Send>,
                ))
            })
            .transpose()?;
        Ok(session.submit_mode(command, mode, recoverable)?)
    }

    /// Save the selection and apply it before the next tool or model request.
    pub fn change_mode(&mut self, mode: PermissionMode) -> Result<()> {
        self.change_mode_for_session(self.current.number, mode)
    }

    pub fn change_mode_for_session(&mut self, number: i64, mode: PermissionMode) -> Result<()> {
        let session = self
            .open
            .get(&number)
            .ok_or(crate::RuntimeError::Closed)?
            .0
            .session
            .clone();
        session.change_mode(mode, || {
            self.remember_mode(number, mode)
                .map_err(|error| crate::RuntimeError::Persistence(error.to_string()))
        })?;
        self.save_preferences(None, Some(mode));
        Ok(())
    }

    fn remember_mode(&mut self, number: i64, mode: PermissionMode) -> Result<()> {
        let (_, cache) = self
            .open
            .get_mut(&number)
            .ok_or(crate::RuntimeError::Closed)?;
        let mut known = cache.policy();
        if known.mode != mode {
            let entry = self
                .catalog
                .sessions
                .entry(number)?
                .filter(|entry| entry.settings == known.settings)
                .ok_or("Session settings changed; reopen the session")?;
            let settings = Choices {
                mode,
                ..cache.choices.clone()
            }
            .encode(self.catalog.mode_key.as_ref(), entry.id.as_str())?;
            let entry = self.catalog.sessions.save_settings(&entry, &settings)?;
            *known = SavedPolicy {
                settings: entry.settings.clone(),
                mode,
            };
            if number == self.current.number {
                self.current = entry;
            }
        }
        drop(known);
        cache.choices.mode = mode;
        if number == self.current.number {
            self.choices.mode = mode;
        }
        Ok(())
    }

    /// Change stamp for polling the catalog on this open session manager.
    pub fn catalog_stamp(&self) -> Result<(i64, u64)> {
        Ok(self.catalog.sessions.stamp()?)
    }

    pub fn list(&self) -> Result<Vec<SessionEntry>> {
        Ok(self.catalog.sessions.list()?)
    }
    /// Find a saved session that may have work to recover, without opening it.
    /// A positive result is only a hint: the runtime still checks every checkpoint.
    pub fn recovery_seed(
        environment: &crate::application::EnvironmentRoot,
        root: &crate::WorkspaceRoot,
    ) -> Result<Option<SessionEntry>> {
        let runtime = Runtime::default();
        runtime.bind_environment(environment.open()?);
        let Some(catalog) = SessionCatalog::find(
            runtime.environment().ok_or(OpenError::NoEnvironment)?,
            root,
            project_data::git_context(root)?,
        )?
        else {
            return Ok(None);
        };
        Ok(catalog
            .list()?
            .into_iter()
            .find(|entry| Self::has_recovery_work(&catalog, entry)))
    }

    fn has_recovery_work(catalog: &SessionCatalog, entry: &SessionEntry) -> bool {
        use crate::session_store::{ExternalActionKind, ExternalActionStatus, ExternalActions};

        let tape = catalog.tape(entry);
        let Ok(_lock) = tape.acquire() else {
            return false;
        };
        if tape.restore().is_ok_and(|saved| saved.resume.is_some()) {
            return true;
        }
        ExternalActions::new(tape).actions().is_ok_and(|actions| {
            actions.iter().any(|action| {
                action.kind == ExternalActionKind::AgentTurn
                    && action.status == ExternalActionStatus::OutcomeUnknown
            })
        })
    }

    /// Candidate background conversations in this folder, without changing focus.
    pub fn background_recovery_candidates(&self) -> Result<Vec<i64>> {
        Ok(self
            .list()?
            .into_iter()
            .filter(|entry| {
                entry.number != self.current.number
                    && !self.open.contains_key(&entry.number)
                    && Self::has_recovery_work(&self.catalog.sessions, entry)
            })
            .map(|entry| entry.number)
            .collect())
    }

    /// Open a background conversation using its saved settings, without selecting it.
    pub fn open_for_recovery(&mut self, number: i64) -> Result<ConfiguredSession> {
        if let Some((view, _)) = self.open.get(&number) {
            return Ok(view.clone());
        }
        let entry = self.catalog.entry(number)?;
        let choices = self.catalog.restore(&self.config, &entry)?;
        self.activate(entry, choices, false)
    }

    pub fn turn_choices_for(&self, number: i64) -> Result<TurnChoices> {
        let (_, cache) = self.open.get(&number).ok_or(crate::RuntimeError::Closed)?;
        let choices = &cache.choices;
        Ok(TurnChoices {
            mode: cache.policy().mode,
            model: choices.model.clone().ok_or("No selected model")?,
            model_source: choices.model_source.unwrap_or_default(),
            profile: choices.profile.clone(),
            effort: choices.reasoning_effort,
        })
    }

    pub fn switch(&mut self, number: i64) -> Result<ConfiguredSession> {
        let e = self
            .catalog
            .sessions
            .entry(number)?
            .ok_or("Unknown workspace session")?;
        let choices = self.catalog.restore(&self.config, &e)?;
        // Another process may have changed the provider or permissions while
        // this view was in the background. Never pair stale tools with new choices.
        if let Some((view, settings)) = self.open.get(&number).cloned()
            && {
                let policy = settings.policy();
                // A removed user key invalidates elevated modes even for unchanged metadata.
                policy.settings == e.settings && policy.mode == choices.mode
            }
            && view.session.state().session_id.as_deref() == Some(e.id.as_str())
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
            self.current = self.catalog.sessions.select(&e)?;
            self.choices = choices;
            return Ok(view);
        }
        self.activate(e, choices, true)
    }
    /// Copies the selected session through the message recorded at `through`
    /// into a new one and selects it.
    pub fn fork_at(
        &mut self,
        source: i64,
        through: agentor_protocol::RecordSeq,
    ) -> Result<ConfiguredSession> {
        if self.current.number != source {
            return Err("Session changed".into());
        }
        let title = format!("Fork #{source} · {}", through.0);
        let entry =
            self.catalog
                .sessions
                .fork(&self.current, TitleSource::User(&title), Some(through))?;
        let number = entry.number;
        let result = self.activate(entry, self.choices.clone(), true);
        if result.is_err() {
            self.delete(number)?;
        }
        result
    }

    /// Selects a new, independent branch before or through the saved message
    /// at `anchor`, its opening transcript record. Does not start a turn.
    pub fn rewind_at(
        &mut self,
        source: i64,
        anchor: agentor_protocol::RecordSeq,
        through: bool,
    ) -> Result<ConfiguredSession> {
        if self.current.number != source {
            return Err("Session changed".into());
        }
        let title = format!("Rewind #{source} · {}", anchor.0);
        let entry = self.catalog.sessions.rewind(
            &self.current,
            TitleSource::User(&title),
            anchor,
            through,
        )?;
        self.activate_rewind(entry)
    }

    /// Saves a replacement for a completed assistant reply in a new branch.
    /// `anchor` identifies the opening transcript record. No turn is started.
    pub fn rewind_edit_reply(
        &mut self,
        source: i64,
        anchor: agentor_protocol::RecordSeq,
        text: String,
    ) -> Result<ConfiguredSession> {
        if self.current.number != source {
            return Err("Session changed".into());
        }
        let title = format!("Rewind #{source} · {}", anchor.0);
        let entry = self.catalog.sessions.rewind_edit_reply(
            &self.current,
            TitleSource::User(&title),
            anchor,
            text,
        )?;
        self.activate_rewind(entry)
    }

    fn activate_rewind(&mut self, entry: SessionEntry) -> Result<ConfiguredSession> {
        let number = entry.number;
        let result = self.activate(entry, self.choices.clone(), true);
        if result.is_err() {
            self.delete(number)?;
        }
        result
    }

    /// The persisted source number of a rewind branch, including hidden sources.
    pub fn rewind_source(&self, number: i64) -> Result<Option<i64>> {
        Ok(self.catalog.sessions.rewind_source(number)?)
    }

    pub fn create(&mut self, title: &str, fork: bool) -> Result<ConfiguredSession> {
        let choices = if fork {
            self.choices.clone()
        } else {
            self.catalog
                .new_choices(&self.config, &self.settings, self.choices.clone())?
        };
        let sessions = &self.catalog.sessions;
        let e = if fork {
            sessions.fork(&self.current, title_source(title), None)?
        } else {
            sessions.create(title_source(title), &[])?
        };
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
        let entry = self.catalog.entry(number)?;
        let entry = self.catalog.sessions.rename(&entry, title)?;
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
            let entry = self.catalog.entry(number)?;
            let sessions = &self.catalog.sessions;
            view.session
                .runtime()
                .close_after(&view.session, true, || -> Result<()> {
                    Ok(sessions.remove(&entry)?)
                })?;
            self.open.remove(&number);
            return Ok(());
        }
        let entry = self.catalog.entry(number)?;
        Ok(self.catalog.sessions.remove(&entry)?)
    }
}

impl crate::SessionHandle {
    fn check_replaceable(&self) -> Result<()> {
        self.permission_policy()?;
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
