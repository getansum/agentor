use std::{
    io,
    path::{Path, PathBuf},
    sync::Arc,
};

use agentor_config::{AgentProfile, Config, ConfigError, EditFormat, ModelConfig};
use agentor_core::{PermissionPolicy, Session};
use agentor_model::ModelProvider;
use agentor_tools::Workspace;
use agentor_workspace::{WorkspaceRoot, WorkspaceRootError};
use thiserror::Error;

use crate::{instructions, provider_setup, tools};

/// Inputs for preparing the workspace, provider, and first model session. The
/// same description opens a worker in `agentor-team`.
pub type BootstrapOptions<'a> = agentor_team::WorkerBootstrap<'a>;

/// Runtime services prepared for a client launch.
pub struct Setup {
    pub session: Session,
    pub provider: Arc<dyn ModelProvider>,
    pub workspace: Workspace,
    pub root: WorkspaceRoot,
    pub editing: tools::Editing,
    /// Where the session sends its web searches.
    pub web_search: tools::WebSearch,
    /// The profile and the model this setup resolved, with the reason for the
    /// model. The client is filled in by the runtime that opens the session.
    pub(crate) origin: agentor_protocol::SessionOrigin,
    /// Explicit home for the skill catalog, if one was supplied by the host.
    pub(crate) skill_home: Option<PathBuf>,
    pub(crate) skill_directory: Option<PathBuf>,
}

/// A failure while preparing the workspace, provider, or session.
#[derive(Debug, Error)]
pub enum SetupError {
    #[error(transparent)]
    Config(#[from] ConfigError),
    #[error("unknown agent profile {0:?}")]
    UnknownProfile(String),
    #[error("unknown model {0:?}; use provider/alias")]
    UnknownModel(String),
    #[error("Choose defaults.model or an agent profile. Available models: {0}")]
    ModelRequired(String),
    #[error("model {model} does not support reasoning effort {effort}")]
    ModelEffort {
        model: String,
        effort: agentor_protocol::ReasoningEffort,
    },
    #[error(transparent)]
    Provider(#[from] provider_setup::ProviderSetupError),
    #[error(transparent)]
    WorkspaceRoot(#[from] WorkspaceRootError),
    #[error(transparent)]
    Workspace(#[from] io::Error),
    #[error(transparent)]
    ToolCatalog(#[from] tools::SetPermissionModeError),
}

/// Resolves configuration and discovers models without sending a chat request.
/// A configured API key environment variable is read during provider construction.
pub fn bootstrap(options: BootstrapOptions<'_>) -> Result<Setup, SetupError> {
    let (config, project) = startup(&options)?;
    // Nothing polls this catalog afterwards, so an expired list is refreshed now.
    let catalog = crate::model_catalog::Catalog::current(config, options.home);
    prepare_catalog(options, catalog, &project)
}

type StartupConfig = (Config, Arc<instructions::WorkspaceInstructions>);
fn startup(options: &BootstrapOptions<'_>) -> Result<StartupConfig, SetupError> {
    agentor_diagnostics::info!(event = "setup_started", workspace = %options.directory.display(), config = ?options.config_path, profile = options.profile, mode = ?options.policy.mode());
    let config = load_config(options.directory, options.home, options.config_path)?;
    let project = load_project(&config, options)?;
    select_profile(&config, options.profile)?;
    Ok((config, project))
}

pub(super) async fn bootstrap_async(options: BootstrapOptions<'_>) -> Result<Setup, SetupError> {
    let (config, project) = startup(&options)?;
    let catalog = crate::model_catalog::Catalog::standalone(config, options.home).await;
    prepare_catalog(options, catalog, &project)
}

fn prepare_catalog(
    options: BootstrapOptions<'_>,
    catalog: crate::model_catalog::Catalog,
    project: &Arc<instructions::WorkspaceInstructions>,
) -> Result<Setup, SetupError> {
    let config = catalog.config();
    let mut setup = prepare(options.directory, &config, options.profile, None, project)?;
    let (model, _) = select_model(&config, select_profile(&config, options.profile)?, None)?;
    catalog.observe(&mut setup.session, &model.provider_name);
    if project.enabled()
        && options.policy.workspace_trust() == agentor_core::WorkspaceTrust::Trusted
    {
        // Standalone startup finds rules from the project marker, which may be
        // above the working directory used as the dispatcher's workspace root.
        instructions::attach_scoped(&mut setup.session, &setup.workspace, project, false);
    }
    Ok(setup)
}

/// Inspect the instructions used by the startup path shared by headless runs and resumes.
/// Paths and profile selection follow startup rules. The policy does not affect the system
/// text. This reads local configuration and instruction files without opening a provider,
/// session database or optional services.
pub fn inspect_prompt(
    options: BootstrapOptions<'_>,
) -> Result<instructions::PromptInspection, SetupError> {
    let config = load_config(options.directory, options.home, options.config_path)?;
    let project = load_project(&config, &options)?;
    let profile = select_profile(&config, options.profile)?;
    let (model, _) = select_model(&config, profile, None)?;
    let root = WorkspaceRoot::new(options.directory)?;
    Ok(instructions::inspect(
        &config,
        model,
        options.profile.zip(profile.map(AgentProfile::instructions)),
        &project,
        root.as_path(),
    ))
}

fn load_config(
    directory: &Path,
    home: Option<&Path>,
    config_path: Option<&Path>,
) -> Result<Config, ConfigError> {
    let config = match config_path {
        Some(path) => Config::load(directory.join(path)),
        None => Config::discover(home, directory),
    };
    config.inspect_err(
        |error| agentor_diagnostics::warn!(event = "setup_failed", stage = "configuration", error = %error),
    )
}

fn load_project(
    config: &Config,
    options: &BootstrapOptions<'_>,
) -> Result<Arc<instructions::WorkspaceInstructions>, ConfigError> {
    let directory = options.directory;
    let root = if config.agents_md() || config.claude_md() {
        agentor_config::project_root(directory)?
    } else {
        directory
    };
    let config_path = options.config_path.map(|path| directory.join(path));
    instructions::WorkspaceInstructions::load(
        config,
        root,
        directory,
        options.home,
        config_path.as_deref(),
    )
    .map(Arc::new)
}

fn select_profile<'a>(
    config: &'a Config,
    name: Option<&str>,
) -> Result<Option<&'a AgentProfile>, SetupError> {
    name.map(|name| {
        config.agent_profile(name).ok_or_else(|| {
            agentor_diagnostics::warn!(event = "setup_failed", stage = "profile", profile = name);
            SetupError::UnknownProfile(name.to_owned())
        })
    })
    .transpose()
}

fn select_model<'a>(
    config: &'a Config,
    profile: Option<&'a AgentProfile>,
    selected: Option<&str>,
) -> Result<(&'a ModelConfig, EditFormat), SetupError> {
    match (selected, profile) {
        (Some(key), _) => config
            .model(key)
            .ok_or_else(|| SetupError::UnknownModel(key.into())),
        (None, profile) => profile
            .and_then(AgentProfile::model_entry)
            .or_else(|| config.default_or_single_model())
            .ok_or_else(|| {
                SetupError::ModelRequired(config.models().collect::<Vec<_>>().join(", "))
            }),
    }
}

/// Rebuild provider, editing tools and model limits together on model changes.
pub(crate) fn bootstrap_configured(
    directory: &Path,
    config: &Config,
    profile: Option<&str>,
    policy: PermissionPolicy,
    selected: Option<(&str, agentor_protocol::ModelSource)>,
    project: &Arc<instructions::WorkspaceInstructions>,
) -> Result<Setup, SetupError> {
    let mut setup = prepare(directory, config, profile, selected, project)?;
    if project.enabled() && policy.workspace_trust() == agentor_core::WorkspaceTrust::Trusted {
        instructions::attach_scoped(&mut setup.session, &setup.workspace, project, true);
    }
    Ok(setup)
}

fn prepare(
    directory: &Path,
    config: &Config,
    profile_name: Option<&str>,
    selected: Option<(&str, agentor_protocol::ModelSource)>,
    project: &instructions::WorkspaceInstructions,
) -> Result<Setup, SetupError> {
    let profile = select_profile(config, profile_name)?;
    let (model, format) = select_model(config, profile, selected.map(|(key, _)| key))?;
    let origin = agentor_protocol::SessionOrigin {
        client: agentor_protocol::ClientKind::Unknown,
        profile: profile_name.map(str::to_owned),
        model: crate::situation::resolved_model(model, profile, selected.map(|(_, source)| source)),
        control: config.environment_control(),
        connection_models: config.connection_models(model),
    };
    let editing = tools::Editing { format };
    let web_search = provider_setup::web_search(config)?;
    let provider = provider_setup::connect(config, model).inspect_err(
        |error| agentor_diagnostics::warn!(event = "setup_failed", stage = "provider", error = %error),
    )?;
    if let Some(effort) = model.reasoning_effort {
        crate::model_catalog::check_reasoning_effort(config, model, effort)?;
    }
    let root = WorkspaceRoot::new(directory).inspect_err(
        |error| agentor_diagnostics::warn!(event = "setup_failed", stage = "workspace_root", error = %error),
    )?;
    let workspace = Workspace::new(&root).inspect_err(
        |error| agentor_diagnostics::warn!(event = "setup_failed", stage = "workspace", kind = ?error.kind()),
    )?;
    let (system, project_start) = instructions::build(
        config,
        model,
        profile.map(AgentProfile::instructions),
        project,
        workspace.root(),
    );
    let mut session = Session::new(model.id.clone(), system, Vec::new())
        .with_project_instruction_start(project_start)
        .with_model_limits(model.context_window, model.max_output_tokens)
        .with_context_policy(config.context_policy());
    session.set_reasoning_effort(model.reasoning_effort);
    session.set_sampling(model.temperature, model.top_p);
    // The tool catalog is installed by the dispatcher that serves this session,
    // so host tools such as `session_goal` are part of it from the first turn.
    agentor_diagnostics::info!(event = "setup_finished", workspace = %root.as_path().display(), model = model.id, context_window = ?model.context_window, max_output_tokens = ?model.max_output_tokens, edit_format = ?editing.format);
    Ok(Setup {
        session,
        provider,
        workspace,
        root,
        editing,
        web_search,
        origin,
        skill_home: project.home().map(Path::to_owned),
        skill_directory: None,
    })
}

#[cfg(test)]
mod tests {
    use std::fs;

    use agentor_config::EditFormat;

    use super::*;

    #[test]
    fn inspects_resolved_blocks_without_connecting_to_the_provider() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        fs::create_dir(root.join(".agentor")).unwrap();
        let nested = root.join("module");
        fs::create_dir(&nested).unwrap();
        for (path, text) in [
            ("AGENTS.md", "Root"),
            ("module/AGENTS.md", "Module"),
            ("base.md", "Custom system"),
            ("first.md", "First"),
            ("second.md", "Second"),
            ("review.md", "Review model"),
        ] {
            fs::write(root.join(path), text).unwrap();
        }
        fs::write(
            root.join("config.toml"),
            r#"
[defaults]
model = "fixture/default"
[providers.fixture]
type = "openai-compatible"
base_url = "http://localhost:1/v1"
api_key_env = "AGENTOR_PROMPT_INSPECTION_UNUSED_KEY"
[providers.fixture.models.default]
id = "default-model"
[providers.fixture.models.review]
id = "review-model"
[prompts]
system = "base.md"
files = ["first.md", "second.md"]
[model_profiles."fixture/review"]
instructions = "review.md"
[agents.Reviewer]
model = "fixture/review"
instructions = "Private profile"
"#,
        )
        .unwrap();
        let inspection = inspect_prompt(BootstrapOptions {
            directory: &nested,
            home: None,
            config_path: Some(Path::new("../config.toml")),
            profile: Some("Reviewer"),
            policy: tools::read_only_policy(),
        })
        .unwrap();
        let text = inspection.system_text();
        let (configured, context) = text.split_at(text.find("Session workspace:").unwrap());
        let configured = configured.trim_end();
        let canonical = WorkspaceRoot::new(&nested).unwrap();
        assert_eq!(
            context.lines().next().unwrap(),
            format!("Session workspace: {:?}", canonical.as_path())
        );
        assert_eq!(
            configured.replace('\\', "/"),
            "Custom system\n\nFirst\n\nSecond\n\nReview model\n\nPrivate profile\n\nProject instructions from AGENTS.md:\nRoot\n\nProject instructions from module/AGENTS.md:\nModule"
        );
        let metadata = serde_json::to_value(&inspection).unwrap();
        assert_eq!(
            metadata,
            serde_json::json!({"sections": [
                {"source":"override", "name":"system", "bytes":13},
                {"source":"configured_addition", "name":"1", "bytes":5},
                {"source":"configured_addition", "name":"2", "bytes":6},
                {"source":"configured_addition", "name":"3", "bytes":12},
                {"source":"agent_profile", "name":"Reviewer", "bytes":15},
                {"source":"project", "name":"AGENTS.md", "bytes":4},
                {"source":"project", "name":Path::new("module").join("AGENTS.md"), "bytes":6},
                {"source":"runtime", "name":"workspace", "bytes":context.len()},
            ]})
        );
        assert!(!root.join(".agentor/local").exists());
    }

    #[test]
    fn inspects_claude_sources_with_explicit_home_and_independent_flags() {
        let directory = tempfile::tempdir().unwrap();
        let home = directory.path().join("home");
        let root = directory.path().join("project");
        let nested = root.join("module");
        for (parent, path, text) in [
            (&home, ".claude/CLAUDE.md", "Home rules @~/home-rules.md"),
            (&home, "home-rules.md", "Home import"),
            (&root, "AGENTS.md", "Agentor rules"),
            (&root, "CLAUDE.md", "Project rules @AGENTS.md"),
            (&root, ".claude/CLAUDE.md", "Alternate project rules"),
            (&root, "CLAUDE.local.md", "Local rules"),
            (&nested, "CLAUDE.md", "Module rules"),
        ] {
            let path = parent.join(path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, text).unwrap();
        }
        fs::create_dir(root.join(".agentor")).unwrap();
        let config = root.join("config.toml");
        let contents = r#"
[providers.fixture]
type = "openai-compatible"
base_url = "http://localhost/v1"
api_key = "fixture"
[providers.fixture.models.model]
id = "test"
"#;
        let inspect = |home: Option<&Path>| {
            inspect_prompt(BootstrapOptions {
                directory: &nested,
                home,
                config_path: Some(&config),
                profile: None,
                policy: tools::read_only_policy(),
            })
            .unwrap()
        };
        fs::write(&config, contents).unwrap();
        let inspection = inspect(Some(&home));
        let text = inspection.system_text();
        for (left, right) in [
            ("Home rules", "Home import"),
            ("Home import", "Agentor rules"),
            ("Agentor rules", "Project rules"),
            ("Project rules", "Alternate project rules"),
            ("Alternate project rules", "Local rules"),
            ("Local rules", "Module rules"),
        ] {
            assert!(text.find(left).unwrap() < text.find(right).unwrap());
        }
        assert_eq!(text.matches("Agentor rules").count(), 1);
        let metadata = serde_json::to_string(&inspection)
            .unwrap()
            .replace("\\\\", "/");
        assert!(metadata.contains("\"source\":\"user\",\"name\":\"~/.claude/CLAUDE.md\""));
        assert!(!metadata.contains("Home rules"));
        assert!(!inspect(None).system_text().contains("Home rules"));
        assert!(
            !inspect(Some(Path::new("home")))
                .system_text()
                .contains("Home rules")
        );

        fs::write(
            &config,
            format!("{contents}\n[prompts]\nclaude_md = false\n"),
        )
        .unwrap();
        let inspection = inspect(Some(&home));
        assert!(inspection.system_text().contains("Agentor rules"));
        assert!(!inspection.system_text().contains("Home rules"));
        assert!(!inspection.system_text().contains("Project rules"));

        fs::write(
            &config,
            format!("{contents}\n[prompts]\nagents_md = false\n"),
        )
        .unwrap();
        fs::write(root.join("CLAUDE.md"), "Project rules").unwrap();
        let inspection = inspect(Some(&home));
        assert!(inspection.system_text().contains("Home rules"));
        assert!(inspection.system_text().contains("Project rules"));
        assert!(!inspection.system_text().contains("Agentor rules"));
    }

    #[test]
    fn resolves_explicit_config_from_the_supplied_directory() {
        let directory = tempfile::tempdir().unwrap();
        fs::write(
            directory.path().join("config.toml"),
            r#"
[defaults]
model = "fixture/default"

[providers.fixture]
type = "openai-compatible"
base_url = "http://localhost/v1"
api_key = "fixture"

[providers.fixture.models.default]
id = "default-model"

[providers.fixture.models.review]
id = "review-model"
edit_format = "hashline"

[agents.Reviewer]
model = "fixture/review"
instructions = "Review the changes."
"#,
        )
        .unwrap();
        let setup = bootstrap(BootstrapOptions {
            directory: directory.path(),
            home: None,
            config_path: Some(Path::new("config.toml")),
            profile: Some("Reviewer"),
            policy: tools::read_only_policy(),
        })
        .unwrap();

        assert_eq!(setup.session.model(), "review-model");
        assert_eq!(setup.editing.format, EditFormat::Hashline);
        assert_eq!(setup.root, WorkspaceRoot::new(directory.path()).unwrap());
        assert_eq!(setup.workspace.root(), setup.root.as_path());
    }
}
