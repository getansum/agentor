use std::{
    io,
    path::{Path, PathBuf},
};

use agentor_config::{AgentProfile, Config, ConfigError, EditFormat, ModelConfig};
use agentor_core::{PermissionPolicy, Session};
use agentor_model::OpenAiCompatible;
use agentor_tools::Workspace;
use agentor_workspace::{WorkspaceRoot, WorkspaceRootError};
use thiserror::Error;

use crate::{instructions, provider_setup, tools};

/// Inputs for preparing the workspace, provider, and first model session.
pub struct BootstrapOptions<'a> {
    /// The caller's existing workspace directory. Discovery requires an absolute path.
    pub directory: &'a Path,
    /// Absolute home directory for user config discovery, if available.
    pub home: Option<&'a Path>,
    /// Explicit config file; relative paths are resolved from `directory`.
    pub config_path: Option<&'a Path>,
    /// Exact, case-sensitive agent profile name; `None` selects the default model.
    pub profile: Option<&'a str>,
    /// Permissions used to build the initial tool catalog.
    pub policy: PermissionPolicy,
}

/// Runtime services prepared for a client launch.
pub struct Setup {
    pub session: Session,
    pub provider: OpenAiCompatible,
    pub workspace: Workspace,
    pub root: WorkspaceRoot,
    pub editing: tools::Editing,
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
    let catalog = crate::model_catalog::Catalog::open(config, options.home);
    prepare_catalog(options, catalog, &project)
}

type StartupConfig = (Config, Vec<(PathBuf, String)>);
fn startup(options: &BootstrapOptions<'_>) -> Result<StartupConfig, SetupError> {
    tracing::info!(event = "setup_started", workspace = %options.directory.display(), config = ?options.config_path, profile = options.profile, mode = ?options.policy.mode());
    let config = load_config(options.directory, options.home, options.config_path)?;
    let project = load_project(&config, options.directory)?;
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
    project: &[(PathBuf, String)],
) -> Result<Setup, SetupError> {
    let config = catalog.config();
    let mut setup = prepare(
        options.directory,
        &config,
        options.profile,
        options.policy,
        None,
        project,
    )?;
    let (model, _) = select_model(&config, select_profile(&config, options.profile)?, None)?;
    catalog.observe(&mut setup.session, &model.provider_name);
    if config.agents_md()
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
    let project = load_project(&config, options.directory)?;
    let profile = select_profile(&config, options.profile)?;
    let (model, _) = select_model(&config, profile, None)?;
    Ok(instructions::inspect(
        &config,
        model,
        options.profile.zip(profile.map(AgentProfile::instructions)),
        &project,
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
        |error| tracing::warn!(event = "setup_failed", stage = "configuration", error = %error),
    )
}

fn load_project(config: &Config, directory: &Path) -> Result<Vec<(PathBuf, String)>, ConfigError> {
    if config.agents_md() {
        agentor_config::project_instructions(agentor_config::project_root(directory)?, directory)
    } else {
        Ok(Vec::new())
    }
}

fn select_profile<'a>(
    config: &'a Config,
    name: Option<&str>,
) -> Result<Option<&'a AgentProfile>, SetupError> {
    name.map(|name| {
        config.agent_profile(name).ok_or_else(|| {
            tracing::warn!(event = "setup_failed", stage = "profile", profile = name);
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
        (_, Some(profile)) => Ok((profile.model(), profile.edit_format())),
        (_, None) => {
            if let Some(model) = config.default_model() {
                return Ok((model, config.edit_format()));
            }
            let mut models = config.models();
            if let Some(key) = models.next()
                && models.next().is_none()
                && let Some(model) = config.model(key)
            {
                return Ok(model);
            }
            Err(SetupError::ModelRequired(
                config.models().collect::<Vec<_>>().join(", "),
            ))
        }
    }
}

/// Rebuild provider, editing tools and model limits together on model changes.
pub fn bootstrap_configured(
    directory: &Path,
    config: &Config,
    profile: Option<&str>,
    policy: PermissionPolicy,
    selected: Option<&str>,
    project: &[(PathBuf, String)],
) -> Result<Setup, SetupError> {
    let mut setup = prepare(directory, config, profile, policy, selected, project)?;
    if config.agents_md() && policy.workspace_trust() == agentor_core::WorkspaceTrust::Trusted {
        instructions::attach_scoped(&mut setup.session, &setup.workspace, project, true);
    }
    Ok(setup)
}

fn prepare(
    directory: &Path,
    config: &Config,
    profile: Option<&str>,
    policy: PermissionPolicy,
    selected: Option<&str>,
    project: &[(PathBuf, String)],
) -> Result<Setup, SetupError> {
    let profile = select_profile(config, profile)?;
    let (model, format) = select_model(config, profile, selected)?;
    let editing = tools::Editing {
        format,
        conflicts: config.edit_conflict_strategy(),
    };
    let provider = provider_setup::connect(model).inspect_err(
        |error| tracing::warn!(event = "setup_failed", stage = "provider", error = %error),
    )?;
    let root = WorkspaceRoot::new(directory).inspect_err(
        |error| tracing::warn!(event = "setup_failed", stage = "workspace_root", error = %error),
    )?;
    let workspace = Workspace::new(&root).inspect_err(
        |error| tracing::warn!(event = "setup_failed", stage = "workspace", kind = ?error.kind()),
    )?;
    let (system, project_start) = instructions::build(
        config,
        model,
        profile.map(AgentProfile::instructions),
        project,
    );
    let mut session = Session::new(model.id.clone(), system, Vec::new())
        .with_project_instruction_start(project_start)
        .with_model_limits(model.context_window, model.max_output_tokens);
    tools::configure_catalog(&mut session, policy, editing.format)?;
    tracing::info!(event = "setup_finished", workspace = %root.as_path().display(), model = model.id, context_window = ?model.context_window, max_output_tokens = ?model.max_output_tokens, edit_format = ?editing.format, edit_conflicts = ?editing.conflicts);
    Ok(Setup {
        session,
        provider,
        workspace,
        root,
        editing,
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
        assert_eq!(
            inspection.system_text().replace('\\', "/"),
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
            ]})
        );
        assert!(!root.join(".agentor/local").exists());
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
