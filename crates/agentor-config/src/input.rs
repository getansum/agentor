use std::{collections::BTreeMap, num::NonZeroU32, path::Path};

use serde::Deserialize;
use url::Url;

use crate::{
    AgentProfile, ApiKeySource, Config, ConfigError, EditConflictStrategy, EditFormat, ModelConfig,
    PromptOverride, PromptSection,
    layers::Sources,
    prompt::{self, ProjectPrompts},
};

pub(crate) fn parse(path: &Path, contents: &str) -> Result<Config, ConfigError> {
    decode(
        toml_deserializer(path, contents)?,
        &Sources::new(path),
        None,
    )
}

pub(crate) fn toml_deserializer<'a>(
    path: &Path,
    contents: &'a str,
) -> Result<toml::de::Deserializer<'a>, ConfigError> {
    toml::de::Deserializer::parse(contents).map_err(|error| invalid_toml(path, &error))
}

pub(crate) fn invalid_toml(path: &Path, error: &toml::de::Error) -> ConfigError {
    ConfigError::InvalidToml {
        path: path.to_owned(),
        offset: error.span().map_or(0, |span| span.start),
    }
}

pub(crate) fn decode<'de>(
    deserializer: impl serde::Deserializer<'de, Error = toml::de::Error>,
    sources: &Sources<'_>,
    project_prompts: Option<ProjectPrompts<'_>>,
) -> Result<Config, ConfigError> {
    let input: ConfigInput = serde_path_to_error::deserialize(deserializer).map_err(|error| {
        // Ошибки TOML и Serde могут содержать исходные значения. В диагностике
        // оставляем только путь к полю и известные имена отсутствующих полей.
        let mut segments: Vec<_> = error
            .path()
            .iter()
            .map_while(|segment| match segment {
                serde_path_to_error::Segment::Map { key } => Some(key.as_str()),
                _ => None,
            })
            .collect();
        let mut field = error.path().to_string();
        let missing = match error.inner().message() {
            "missing field `defaults`" => Some("defaults"),
            "missing field `model`" => Some("model"),
            "missing field `instructions`" => Some("instructions"),
            "missing field `providers`" => Some("providers"),
            "missing field `type`" => Some("type"),
            "missing field `base_url`" => Some("base_url"),
            "missing field `models`" => Some("models"),
            "missing field `id`" => Some("id"),
            _ => None,
        };
        if let Some(missing) = missing {
            segments.push(missing);
            field = if field == "." {
                missing.to_owned()
            } else {
                format!("{field}.{missing}")
            };
        }
        ConfigError::InvalidField {
            path: sources.path(&segments).to_owned(),
            field,
            message: if missing.is_some() {
                "required field is missing"
            } else {
                "value does not match the configuration schema"
            },
        }
    })?;

    input.resolve(sources, project_prompts)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ConfigInput {
    defaults: DefaultsInput,
    providers: BTreeMap<String, ProviderInput>,
    #[serde(default)]
    prompts: PromptsInput,
    #[serde(default)]
    model_profiles: BTreeMap<String, ModelProfileInput>,
    #[serde(default)]
    agents: BTreeMap<String, AgentInput>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AgentInput {
    model: String,
    instructions: String,
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct PromptsInput {
    system: Option<String>,
    agents_md: Option<bool>,
    #[serde(default)]
    files: Vec<String>,
    #[serde(default)]
    sections: PromptSectionsInput,
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct PromptSectionsInput {
    coding: Option<String>,
    interaction: Option<String>,
    identity: Option<String>,
    codebase: Option<String>,
    validation: Option<String>,
    destructive_actions: Option<String>,
    autonomy: Option<String>,
    clarification: Option<String>,
    communication: Option<String>,
    final_answer: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ModelProfileInput {
    instructions: String,
}

impl PromptSectionsInput {
    fn parts(&self) -> impl Iterator<Item = (PromptSection, &'static str, &str)> {
        use PromptSection as P;
        [
            (P::Identity, "prompts.sections.identity", &self.identity),
            (P::Codebase, "prompts.sections.codebase", &self.codebase),
            (
                P::Validation,
                "prompts.sections.validation",
                &self.validation,
            ),
            (
                P::DestructiveActions,
                "prompts.sections.destructive_actions",
                &self.destructive_actions,
            ),
            (P::Autonomy, "prompts.sections.autonomy", &self.autonomy),
            (
                P::Clarification,
                "prompts.sections.clarification",
                &self.clarification,
            ),
            (
                P::Communication,
                "prompts.sections.communication",
                &self.communication,
            ),
            (
                P::FinalAnswer,
                "prompts.sections.final_answer",
                &self.final_answer,
            ),
        ]
        .into_iter()
        .filter_map(|(part, field, file)| file.as_deref().map(|file| (part, field, file)))
    }
}

impl PromptsInput {
    fn resolve_base(
        &self,
        sources: &Sources<'_>,
        project: Option<ProjectPrompts<'_>>,
    ) -> Result<Option<PromptOverride>, ConfigError> {
        let system_path = sources.path(&["prompts", "system"]);
        let coding_path = sources.path(&["prompts", "sections", "coding"]);
        let interaction_path = sources.path(&["prompts", "sections", "interaction"]);
        let s = &self.sections;
        let mut parts = BTreeMap::new();
        for (part, field, file) in s.parts() {
            let path = sources.path(&field.split('.').collect::<Vec<_>>());
            let group = match part {
                PromptSection::Clarification
                | PromptSection::Communication
                | PromptSection::FinalAnswer => s
                    .interaction
                    .as_ref()
                    .map(|_| (interaction_path, "prompts.sections.interaction")),
                _ => s
                    .coding
                    .as_ref()
                    .map(|_| (coding_path, "prompts.sections.coding")),
            };
            if let Some((other_path, other_field)) = self
                .system
                .as_ref()
                .map(|_| (system_path, "prompts.system"))
                .or(group)
            {
                return Err(ConfigError::SectionConflict {
                    path: path.into(),
                    field,
                    other_path: other_path.into(),
                    other_field,
                });
            }
            parts.insert(part, (path, field, file));
        }
        match (&self.system, &self.sections.coding) {
            (Some(system), Some(coding)) if system_path == coding_path => {
                Err(ConfigError::PromptConflict {
                    path: system_path.to_owned(),
                    system: system.into(),
                    coding: coding.into(),
                })
            }
            (Some(_), Some(_)) => Err(ConfigError::LayeredPromptConflict {
                system_config: system_path.to_owned(),
                coding_config: coding_path.to_owned(),
            }),
            (Some(file), None) => {
                if let Some(interaction) = &self.sections.interaction {
                    return Err(ConfigError::InteractionConflict {
                        system_config: system_path.into(),
                        system: file.into(),
                        section_config: sources
                            .path(&["prompts", "sections", "interaction"])
                            .into(),
                        interaction: interaction.into(),
                    });
                }
                prompt::load_text(system_path, "prompts.system", file, project)
                    .map(PromptOverride::System)
                    .map(Some)
            }
            (None, coding) => {
                let coding = coding
                    .as_ref()
                    .map(|file| {
                        prompt::load_text(coding_path, "prompts.sections.coding", file, project)
                    })
                    .transpose()?;
                let interaction = s
                    .interaction
                    .as_ref()
                    .map(|file| {
                        prompt::load_text(
                            interaction_path,
                            "prompts.sections.interaction",
                            file,
                            project,
                        )
                    })
                    .transpose()?;
                if !parts.is_empty() {
                    let parts = parts
                        .into_iter()
                        .map(|(part, (path, field, file))| {
                            Ok((part, prompt::load_text(path, field, file, project)?))
                        })
                        .collect::<Result<_, ConfigError>>()?;
                    Ok(Some(PromptOverride::Custom {
                        coding,
                        interaction,
                        parts,
                    }))
                } else if let Some(interaction) = interaction {
                    Ok(Some(PromptOverride::Sections {
                        coding,
                        interaction,
                    }))
                } else {
                    Ok(coding.map(PromptOverride::Coding))
                }
            }
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DefaultsInput {
    model: String,
    #[serde(default)]
    edit_conflict_strategy: EditConflictStrategy,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ProviderInput {
    #[serde(rename = "type")]
    _kind: ProviderKind,
    base_url: String,
    api_key_env: Option<String>,
    api_key: Option<String>,
    models: BTreeMap<String, ModelInput>,
}

#[derive(Deserialize)]
enum ProviderKind {
    #[serde(rename = "openai-compatible")]
    OpenAiCompatible,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ModelInput {
    id: String,
    context_window: Option<NonZeroU32>,
    max_output_tokens: Option<NonZeroU32>,
    #[serde(default)]
    edit_format: EditFormat,
}

impl ConfigInput {
    fn resolve(
        self,
        sources: &Sources<'_>,
        project: Option<ProjectPrompts<'_>>,
    ) -> Result<Config, ConfigError> {
        let path = sources.path(&["defaults", "model"]);
        let default_error = |message| field_error(path, "defaults.model".to_owned(), message);
        let (provider_name, alias) =
            split_model_reference(&self.defaults.model).map_err(default_error)?;
        let mut default_model = None;
        let mut providers = BTreeMap::new();
        for (name, provider) in self.providers {
            let provider = provider.validate(sources.path(&["providers"]), &name)?;
            if name == provider_name {
                default_model = Some(provider.select_model(&name, alias).map_err(default_error)?);
            }
            providers.insert(name, provider);
        }
        let (default_model, edit_format) = default_model
            .ok_or_else(|| default_error("the referenced provider is not configured"))?;
        let mut agent_profiles = BTreeMap::new();
        for (name, agent) in self.agents {
            let profile = agent.resolve(sources, &name, &providers)?;
            agent_profiles.insert(name, profile);
        }
        let mut models = BTreeMap::new();
        for (name, provider) in &providers {
            for alias in provider.models.keys() {
                models.insert(
                    format!("{name}/{alias}"),
                    provider.select_model(name, alias).map_err(default_error)?,
                );
            }
        }
        let base = self.prompts.resolve_base(sources, project)?;
        let files_path = sources.path(&["prompts", "files"]);
        let files = self
            .prompts
            .files
            .iter()
            .map(|file| prompt::load_text(files_path, "prompts.files", file, project))
            .collect::<Result<_, _>>()?;
        let mut model_prompts = BTreeMap::new();
        for (key, profile) in self.model_profiles {
            let path = sources.path(&["model_profiles", &key, "instructions"]);
            if !models.contains_key(&key) {
                return Err(field_error(
                    path,
                    format!("model_profiles.{key}"),
                    "expected a configured provider/alias",
                ));
            }
            let text = prompt::load_text(
                path,
                "model_profiles.instructions",
                &profile.instructions,
                project,
            )?;
            model_prompts.insert(key, text);
        }
        Ok(Config::new(
            models,
            default_model,
            prompt::Prompts {
                base,
                files,
                models: model_prompts,
                agents_md: self.prompts.agents_md.unwrap_or(true),
            },
            self.defaults.edit_conflict_strategy,
            edit_format,
            agent_profiles,
        ))
    }
}

impl AgentInput {
    fn resolve(
        self,
        sources: &Sources<'_>,
        name: &str,
        providers: &BTreeMap<String, ValidatedProvider>,
    ) -> Result<AgentProfile, ConfigError> {
        if !valid_alias(name) {
            return Err(field_error(
                sources.path(&["agents", name]),
                format!("agents.{name}"),
                "invalid agent name",
            ));
        }
        let model_error = |message| {
            field_error(
                sources.path(&["agents", name, "model"]),
                format!("agents.{name}.model"),
                message,
            )
        };
        let (provider_name, alias) = split_model_reference(&self.model).map_err(model_error)?;
        let provider = providers
            .get(provider_name)
            .ok_or_else(|| model_error("the referenced provider is not configured"))?;
        let (model, edit_format) = provider
            .select_model(provider_name, alias)
            .map_err(model_error)?;
        if self.instructions.trim().is_empty() {
            return Err(field_error(
                sources.path(&["agents", name, "instructions"]),
                format!("agents.{name}.instructions"),
                "expected non-blank instruction text",
            ));
        }
        Ok(AgentProfile::new(model, edit_format, self.instructions))
    }
}

struct ValidatedProvider {
    base_url: Url,
    api_key: ApiKeySource,
    models: BTreeMap<String, ModelInput>,
}

impl ProviderInput {
    fn validate(self, path: &Path, name: &str) -> Result<ValidatedProvider, ConfigError> {
        let provider_error =
            |field, message| field_error(path, format!("providers.{name}{field}"), message);
        if !valid_alias(name) {
            return Err(provider_error("", "invalid provider name"));
        }
        let base_url = parse_base_url(&self.base_url).ok_or_else(|| {
            provider_error(
                ".base_url",
                "expected an absolute HTTP(S) URL without credentials, query or fragment",
            )
        })?;
        let api_key = match (self.api_key_env, self.api_key) {
            (Some(name), None) if valid_env_name(&name) => ApiKeySource::Env(name),
            (Some(_), None) => {
                return Err(provider_error(
                    ".api_key_env",
                    "expected an environment variable name using letters, digits and underscores, starting with a letter or underscore",
                ));
            }
            (None, Some(key))
                if !key.is_empty() && key.bytes().all(|byte| byte.is_ascii_graphic()) =>
            {
                ApiKeySource::Inline(key.into())
            }
            (None, Some(_)) => {
                return Err(provider_error(
                    ".api_key",
                    "expected a non-empty API key with visible ASCII characters",
                ));
            }
            _ => {
                return Err(provider_error(
                    "",
                    "configure exactly one of api_key or api_key_env",
                ));
            }
        };
        for (alias, model) in &self.models {
            if !valid_alias(alias) {
                return Err(provider_error(".models", "invalid model alias"));
            }
            if !valid_name(&model.id) {
                return Err(field_error(
                    path,
                    format!("providers.{name}.models.{alias}.id"),
                    "expected a non-empty model ID without surrounding whitespace or control characters",
                ));
            }
            if let (Some(window), Some(output)) = (model.context_window, model.max_output_tokens)
                && output >= window
            {
                return Err(field_error(
                    path,
                    format!("providers.{name}.models.{alias}.max_output_tokens"),
                    "expected a value smaller than context_window",
                ));
            }
        }
        Ok(ValidatedProvider {
            base_url,
            api_key,
            models: self.models,
        })
    }
}

impl ValidatedProvider {
    fn select_model(
        &self,
        name: &str,
        alias: &str,
    ) -> Result<(ModelConfig, EditFormat), &'static str> {
        let model = self
            .models
            .get(alias)
            .ok_or("the referenced model alias is not configured")?;
        let config = ModelConfig {
            provider_name: name.to_owned(),
            alias: alias.to_owned(),
            id: model.id.clone(),
            context_window: model.context_window,
            max_output_tokens: model.max_output_tokens,
            base_url: self.base_url.clone(),
            api_key: self.api_key.clone(),
        };
        Ok((config, model.edit_format))
    }
}

fn field_error(path: &Path, field: String, message: &'static str) -> ConfigError {
    ConfigError::InvalidField {
        path: path.to_owned(),
        field,
        message,
    }
}

fn split_model_reference(reference: &str) -> Result<(&str, &str), &'static str> {
    reference
        .split_once('/')
        .filter(|(provider, alias)| valid_alias(provider) && valid_alias(alias))
        .ok_or("expected a reference of the form provider/model")
}

fn valid_name(name: &str) -> bool {
    !name.is_empty() && name.trim() == name && !name.chars().any(char::is_control)
}

fn valid_alias(name: &str) -> bool {
    valid_name(name) && !name.contains('/')
}

fn valid_env_name(name: &str) -> bool {
    let mut bytes = name.bytes();
    bytes
        .next()
        .is_some_and(|b| b.is_ascii_alphabetic() || b == b'_')
        && bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

fn parse_base_url(raw: &str) -> Option<Url> {
    let (scheme, rest) = raw.split_once("://")?;
    let authority = rest.split(['/', '?', '#']).next()?;
    if authority.is_empty()
        || authority.contains('@')
        || raw.contains(|c: char| c.is_whitespace() || c.is_control() || c == '\\')
    {
        return None;
    }
    let url = Url::parse(raw).ok()?;
    (scheme.eq_ignore_ascii_case(url.scheme())
        && matches!(url.scheme(), "http" | "https")
        && url.has_host()
        && url.query().is_none()
        && url.fragment().is_none())
    .then_some(url)
}
