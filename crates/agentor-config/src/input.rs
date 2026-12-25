use std::{collections::BTreeMap, num::NonZeroU32, path::Path, sync::Arc};

use serde::Deserialize;
use url::Url;

use crate::{
    AgentProfile, ApiKeySource, Config, ConfigError, EditConflictStrategy, EditFormat, ModelConfig,
    PromptOverride, PromptSection, ProviderKind, YandexConfig,
    config::ModelEntry,
    layers::Sources,
    prompt::{self, ProjectPrompts},
    yandex,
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
    #[serde(default)]
    defaults: DefaultsInput,
    providers: BTreeMap<String, ProviderInput>,
    #[serde(default)]
    prompts: PromptsInput,
    #[serde(default)]
    model_profiles: BTreeMap<String, ModelProfileInput>,
    #[serde(default)]
    agents: BTreeMap<String, AgentInput>,
    #[serde(default)]
    environment_control: EnvironmentControlInput,
    #[serde(default)]
    context: ContextInput,
    #[serde(default)]
    web_search: WebSearchInput,
}

/// `[web_search]`: accepted only from the user config or an explicit `--config` file,
/// so a project cannot choose who receives the queries.
#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct WebSearchInput {
    #[serde(default)]
    provider: SearchProviderInput,
    api_key_env: Option<String>,
    api_key: Option<String>,
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "lowercase")]
enum SearchProviderInput {
    #[default]
    Exa,
    DuckDuckGo,
}

impl WebSearchInput {
    fn resolve(self, sources: &Sources<'_>) -> Result<crate::WebSearchConfig, ConfigError> {
        let error = |field: &str, message| {
            field_error(
                sources.path(&["web_search", field]),
                format!("web_search.{field}"),
                message,
            )
        };
        let api_key = key_source(self.api_key_env, self.api_key)
            .map_err(|(field, message)| error(field, message))?;
        match self.provider {
            SearchProviderInput::Exa => Ok(crate::WebSearchConfig::Exa { api_key }),
            SearchProviderInput::DuckDuckGo if api_key.is_none() => {
                Ok(crate::WebSearchConfig::DuckDuckGo)
            }
            SearchProviderInput::DuckDuckGo => {
                Err(error("provider", "duckduckgo does not take an API key"))
            }
        }
    }
}

/// The key given by at most one of `api_key_env` and `api_key`; an error names the field.
fn key_source(
    env: Option<String>,
    inline: Option<String>,
) -> Result<Option<ApiKeySource>, (&'static str, &'static str)> {
    match (env, inline) {
        (None, None) => Ok(None),
        (Some(_), Some(_)) => Err(("api_key", "configure exactly one of api_key or api_key_env")),
        (Some(name), None) if valid_env_name(&name) => Ok(Some(ApiKeySource::Env(name))),
        (Some(_), None) => Err((
            "api_key_env",
            "expected an environment variable name using letters, digits and underscores, starting with a letter or underscore",
        )),
        (None, Some(key)) if !key.is_empty() && key.bytes().all(|byte| byte.is_ascii_graphic()) => {
            Ok(Some(ApiKeySource::Inline(key.into())))
        }
        (None, Some(_)) => Err((
            "api_key",
            "expected a non-empty API key with visible ASCII characters",
        )),
    }
}

/// `[context]`: absent fields keep the defaults of [`agentor_protocol::ContextPolicy`].
#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct ContextInput {
    max_input_tokens: Option<NonZeroU32>,
    reduce_at: Option<u8>,
    compact_at: Option<u8>,
    compact_to: Option<u8>,
}

impl ContextInput {
    fn resolve(
        self,
        sources: &Sources<'_>,
    ) -> Result<agentor_protocol::ContextPolicy, ConfigError> {
        let default = agentor_protocol::ContextPolicy::default();
        let policy = agentor_protocol::ContextPolicy {
            max_input_tokens: self.max_input_tokens,
            reduce_at: self.reduce_at.unwrap_or(default.reduce_at),
            compact_at: self.compact_at.unwrap_or(default.compact_at),
            compact_to: self.compact_to.unwrap_or(default.compact_to),
        };
        policy.validate().map_err(|error| {
            field_error(
                sources.path(&["context", error.field]),
                format!("context.{}", error.field),
                error.message,
            )
        })?;
        Ok(policy)
    }
}

/// `[environment_control]`: accepted only from the user config or an explicit
/// `--config` file, so a project cannot widen what its model may control.
#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct EnvironmentControlInput {
    #[serde(default)]
    mode: agentor_protocol::ControlMode,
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
    claude_md: Option<bool>,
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

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct DefaultsInput {
    model: Option<String>,
    #[serde(default)]
    edit_conflict_strategy: EditConflictStrategy,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ProviderInput {
    discovery: Option<bool>,
    #[serde(rename = "type")]
    kind: ProviderKind,
    base_url: Option<String>,
    folder_id: Option<String>,
    protocol: Option<crate::Protocol>,
    auth: Option<String>,
    account: Option<String>,
    #[serde(default)]
    accounts: BTreeMap<String, String>,
    api_key_env: Option<String>,
    api_key: Option<String>,
    max_retries: Option<u32>,
    idle_timeout: Option<NonZeroU32>,
    recovery_window: Option<NonZeroU32>,
    max_retry_delay: Option<NonZeroU32>,
    count_keep_alive: Option<bool>,
    output_limit_field: Option<crate::OutputLimitField>,
    stream_usage: Option<bool>,
    replay_reasoning: Option<bool>,
    reasoning_summaries: Option<bool>,
    #[serde(default)]
    models: BTreeMap<String, ModelInput>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ModelInput {
    id: String,
    context_window: Option<NonZeroU32>,
    vision: Option<bool>,
    reasoning_effort: Option<agentor_protocol::ReasoningEffort>,
    reasoning_efforts: Option<Vec<agentor_protocol::ReasoningEffort>>,
    #[serde(default)]
    deepseek_thinking: bool,
    #[serde(default)]
    require_responses_state: bool,
    max_output_tokens: Option<NonZeroU32>,
    temperature: Option<f32>,
    top_p: Option<f32>,
    #[serde(default)]
    edit_format: EditFormat,
}

impl ConfigInput {
    fn resolve(
        self,
        sources: &Sources<'_>,
        project: Option<ProjectPrompts<'_>>,
    ) -> Result<Config, ConfigError> {
        let context_policy = self.context.resolve(sources)?;
        let web_search = self.web_search.resolve(sources)?;
        let path = sources.path(&["defaults", "model"]);
        let default_error = |message| field_error(path, "defaults.model".to_owned(), message);
        let mut providers = BTreeMap::new();
        for (name, provider) in self.providers {
            let provider = provider.validate(sources.path(&["providers"]), &name)?;
            providers.insert(name, provider);
        }
        if providers.is_empty() {
            return Err(field_error(
                sources.path(&["providers"]),
                "providers".into(),
                "expected at least one provider",
            ));
        }
        let mut models = BTreeMap::new();
        for (name, provider) in &providers {
            for alias in provider.models.keys() {
                models.insert(
                    format!("{name}/{alias}"),
                    provider.select_model(name, alias),
                );
            }
        }
        if let Some(key) = &self.defaults.model {
            let (name, id) = split_model_reference(key).map_err(default_error)?;
            let provider = providers
                .get(name)
                .ok_or_else(|| default_error("the referenced provider is not configured"))?;
            models
                .entry(key.clone())
                .or_insert_with(|| provider.select_model(name, id));
        }
        let mut agent_profiles = BTreeMap::new();
        for (name, agent) in self.agents {
            let profile = agent.resolve(sources, &name, &providers, &mut models)?;
            agent_profiles.insert(name, profile);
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
            if !split_model_reference(&key).is_ok_and(|(name, _)| providers.contains_key(name)) {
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
            self.defaults.model,
            prompt::Prompts {
                base,
                files,
                models: model_prompts,
                agents_md: self.prompts.agents_md.unwrap_or(true),
                claude_md: self.prompts.claude_md.unwrap_or(true),
            },
            self.defaults.edit_conflict_strategy,
            self.environment_control.mode,
            providers
                .into_iter()
                .map(|(name, p)| {
                    (
                        name,
                        crate::ProviderConfig {
                            kind: p.kind,
                            protocol: p.protocol,
                            base_url: p.base_url,
                            api_key: p.api_key,
                            discovery: p.discovery,
                            yandex: p.yandex,
                            transport: p.transport,
                        },
                    )
                })
                .collect(),
            agent_profiles,
        )
        .with_context_policy(context_policy)
        .with_web_search(web_search))
    }
}

impl AgentInput {
    fn resolve(
        self,
        sources: &Sources<'_>,
        name: &str,
        providers: &BTreeMap<String, ValidatedProvider>,
        models: &mut BTreeMap<String, Arc<ModelEntry>>,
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
        let model = if self.model == "current" {
            None
        } else {
            let (provider_name, alias) = split_model_reference(&self.model).map_err(model_error)?;
            let provider = providers
                .get(provider_name)
                .ok_or_else(|| model_error("the referenced provider is not configured"))?;
            Some(Arc::clone(models.entry(self.model.clone()).or_insert_with(
                || provider.select_model(provider_name, alias),
            )))
        };
        if self.instructions.trim().is_empty() {
            return Err(field_error(
                sources.path(&["agents", name, "instructions"]),
                format!("agents.{name}.instructions"),
                "expected non-blank instruction text",
            ));
        }
        Ok(AgentProfile::new(model, self.instructions))
    }
}

struct ValidatedProvider {
    kind: ProviderKind,
    protocol: crate::Protocol,
    discovery: bool,
    base_url: Url,
    api_key: ApiKeySource,
    yandex: Option<YandexConfig>,
    transport: crate::TransportConfig,
    models: BTreeMap<String, ModelInput>,
}

impl ProviderInput {
    fn validate(self, path: &Path, name: &str) -> Result<ValidatedProvider, ConfigError> {
        let provider_error =
            |field, message| field_error(path, format!("providers.{name}{field}"), message);
        if !valid_alias(name) {
            return Err(provider_error("", "invalid provider name"));
        }
        let native = self.kind == ProviderKind::OpenAi;
        let yandex = self.kind == ProviderKind::YandexAiStudio;
        let local_protocol = self.kind.local_protocol();
        let protocol = self.protocol.or(local_protocol).unwrap_or(if native {
            crate::Protocol::Responses
        } else if yandex {
            yandex::DEFAULT_PROTOCOL
        } else {
            crate::Protocol::ChatCompletions
        });
        match self.kind {
            ProviderKind::Ollama if local_protocol != Some(protocol) => {
                return Err(provider_error(".protocol", "Ollama uses ollama-native"));
            }
            ProviderKind::LlamaCpp if local_protocol != Some(protocol) => {
                return Err(provider_error(
                    ".protocol",
                    "llama.cpp uses chat-completions",
                ));
            }
            _ if local_protocol.is_none() && protocol == crate::Protocol::OllamaNative => {
                return Err(provider_error(".protocol", "ollama-native requires Ollama"));
            }
            _ => {}
        }
        let url = match (
            native,
            self.base_url
                .as_deref()
                .or(self.kind.local_default_base_url()),
        ) {
            (true, None | Some("https://api.openai.com/v1")) => "https://api.openai.com/v1",
            (false, None) if yandex => yandex::DEFAULT_BASE_URL,
            (false, Some(url)) => url,
            _ => {
                return Err(provider_error(
                    ".base_url",
                    "expected a provider API URL; openai uses its fixed API origin",
                ));
            }
        };
        let base_url = parse_base_url(url).ok_or_else(|| {
            provider_error(
                ".base_url",
                "expected an absolute HTTP(S) URL without credentials, query or fragment",
            )
        })?;
        if self
            .accounts
            .iter()
            .any(|(name, id)| !valid_alias(name) || !valid_alias(id))
            || (self.auth.as_deref() != Some("stored")
                && (self.account.is_some() || !self.accounts.is_empty()))
        {
            return Err(provider_error(".accounts", "invalid stored accounts"));
        }
        let api_key = if let Some(method) = self.auth {
            if self.api_key_env.is_some() || self.api_key.is_some() {
                return Err(provider_error(
                    ".auth",
                    "conflicting authentication sources",
                ));
            }
            match method.as_str() {
                "none" if !native => ApiKeySource::Anonymous,
                "stored" => match self.account {
                    Some(account) => ApiKeySource::Stored {
                        id: self
                            .accounts
                            .get(&account)
                            .ok_or_else(|| provider_error(".account", "unknown account"))?
                            .clone(),
                        account,
                    },
                    None => ApiKeySource::Disconnected,
                },
                _ => return Err(provider_error(".auth", "expected stored or none")),
            }
        } else {
            // Neither and both are the same mistake here: a connection needs one source.
            let key = if self.api_key_env.is_some() && self.api_key.is_some() {
                None
            } else {
                key_source(self.api_key_env, self.api_key)
                    .map_err(|(field, message)| match field {
                        "api_key_env" => provider_error(".api_key_env", message),
                        _ => provider_error(".api_key", message),
                    })?
                    .or(local_protocol.map(|_| ApiKeySource::Anonymous))
            };
            key.ok_or_else(|| {
                provider_error("", "configure exactly one of api_key or api_key_env")
            })?
        };
        let yandex = yandex::validate(yandex, self.folder_id, provider_error)?;
        // A field of another wire format would be silently ignored; reject it instead.
        if protocol != crate::Protocol::ChatCompletions {
            if self.output_limit_field.is_some() {
                return Err(provider_error(
                    ".output_limit_field",
                    "requires Chat Completions",
                ));
            }
            if self.stream_usage.is_some() {
                return Err(provider_error(".stream_usage", "requires Chat Completions"));
            }
        }
        if self.replay_reasoning.is_some()
            && (!matches!(
                self.kind,
                ProviderKind::OpenAiCompatible | ProviderKind::LlamaCpp
            ) || protocol != crate::Protocol::ChatCompletions)
        {
            return Err(provider_error(
                ".replay_reasoning",
                "requires openai-compatible or llama-cpp Chat Completions",
            ));
        }
        if self.reasoning_summaries.is_some() && protocol != crate::Protocol::Responses {
            return Err(provider_error(".reasoning_summaries", "requires Responses"));
        }
        let transport = crate::TransportConfig {
            max_retries: self.max_retries,
            idle_timeout: self.idle_timeout,
            recovery_window: self.recovery_window,
            max_retry_delay: self.max_retry_delay,
            count_keep_alive: self.count_keep_alive,
            output_limit_field: self.output_limit_field,
            stream_usage: self.stream_usage,
            replay_reasoning: self.replay_reasoning,
            reasoning_summaries: self.reasoning_summaries,
        };
        for (alias, model) in &self.models {
            if model.deepseek_thinking
                && (self.kind != ProviderKind::OpenAiCompatible
                    || protocol != crate::Protocol::ChatCompletions)
            {
                return Err(field_error(
                    path,
                    format!("providers.{name}.models.{alias}.deepseek_thinking"),
                    "requires openai-compatible Chat Completions",
                ));
            }
            if model.require_responses_state
                && (!matches!(
                    self.kind,
                    ProviderKind::OpenAiCompatible | ProviderKind::OpenAi
                ) || protocol != crate::Protocol::Responses)
            {
                return Err(field_error(
                    path,
                    format!("providers.{name}.models.{alias}.require_responses_state"),
                    "requires OpenAI-compatible Responses",
                ));
            }
            if let Some(levels) = &model.reasoning_efforts {
                if levels
                    .iter()
                    .enumerate()
                    .any(|(i, level)| levels[..i].contains(level))
                {
                    return Err(field_error(
                        path,
                        format!("providers.{name}.models.{alias}.reasoning_efforts"),
                        "expected distinct effort levels",
                    ));
                }
                if model
                    .reasoning_effort
                    .is_some_and(|effort| !levels.contains(&effort))
                {
                    return Err(field_error(
                        path,
                        format!("providers.{name}.models.{alias}.reasoning_effort"),
                        "expected a level from reasoning_efforts",
                    ));
                }
            }
            if model
                .temperature
                .is_some_and(|value| !(0.0..=2.0).contains(&value))
            {
                return Err(field_error(
                    path,
                    format!("providers.{name}.models.{alias}.temperature"),
                    "expected a value from 0 to 2",
                ));
            }
            if model
                .top_p
                .is_some_and(|value| !(value > 0.0 && value <= 1.0))
            {
                return Err(field_error(
                    path,
                    format!("providers.{name}.models.{alias}.top_p"),
                    "expected a value above 0 and at most 1",
                ));
            }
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
            kind: self.kind,
            protocol,
            discovery: self.discovery.unwrap_or(true)
                && !matches!(api_key, ApiKeySource::Disconnected),
            base_url,
            api_key,
            yandex,
            transport,
            models: self.models,
        })
    }
}

impl ValidatedProvider {
    fn select_model(&self, name: &str, alias: &str) -> Arc<ModelEntry> {
        let model = self.models.get(alias);
        Arc::new(ModelEntry {
            model: ModelConfig {
                vision: model.and_then(|m| m.vision),
                reasoning_effort: model.and_then(|m| m.reasoning_effort),
                reasoning_efforts: model.and_then(|m| m.reasoning_efforts.clone()),
                deepseek_thinking: model.is_some_and(|m| m.deepseek_thinking),
                require_responses_state: model.is_some_and(|m| m.require_responses_state),
                provider_name: name.to_owned(),
                alias: alias.to_owned(),
                id: model.map_or_else(|| alias.to_owned(), |m| m.id.clone()),
                context_window: model.and_then(|m| m.context_window),
                max_output_tokens: model.and_then(|m| m.max_output_tokens),
                temperature: model.and_then(|m| m.temperature),
                top_p: model.and_then(|m| m.top_p),
            },
            edit_format: model.map(|m| m.edit_format).unwrap_or_default(),
            needs_catalog_id: model.is_none(),
        })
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
        .filter(|(provider, id)| valid_alias(provider) && id.split('/').all(valid_name))
        .ok_or("expected a reference of the form provider/model")
}

pub(crate) fn valid_name(name: &str) -> bool {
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
