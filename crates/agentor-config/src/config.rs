use std::{collections::BTreeMap, fmt, fs, num::NonZeroU32, path::Path, sync::Arc};

use serde::Deserialize;
use url::Url;

use crate::{ConfigError, PromptOverride, YandexConfig, input, layers};

/// Проверенная конфигурация с разрешёнными ссылками на модели.
#[derive(Clone, Debug)]
pub struct Config {
    providers: BTreeMap<String, ProviderConfig>,
    models: BTreeMap<String, Arc<ModelEntry>>,
    default_model: Option<String>,
    prompts: Arc<crate::prompt::Prompts>,
    edit_conflict_strategy: EditConflictStrategy,
    environment_control: agentor_protocol::ControlMode,
    context_policy: agentor_protocol::ContextPolicy,
    agent_profiles: BTreeMap<String, AgentProfile>,
    web_search: WebSearchConfig,
}

/// `[web_search]`: the services that receive the model's search queries.
#[derive(Clone, Debug)]
pub enum WebSearchConfig {
    /// Exa, without a key if none is given, then DuckDuckGo.
    Exa { api_key: Option<ApiKeySource> },
    /// DuckDuckGo alone.
    DuckDuckGo,
}

impl Default for WebSearchConfig {
    fn default() -> Self {
        Self::Exa { api_key: None }
    }
}

#[derive(Clone, Debug)]
pub struct ProviderConfig {
    pub kind: ProviderKind,
    pub protocol: Protocol,
    pub discovery: bool,
    pub base_url: Url,
    pub api_key: ApiKeySource,
    pub yandex: Option<YandexConfig>,
    pub transport: TransportConfig,
}

/// Transport overrides of one connection. An absent value keeps the adapter default.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TransportConfig {
    /// Attempts after the first one; zero disables recovery.
    pub max_retries: Option<u32>,
    /// Seconds without progress after which a request is abandoned as stalled.
    pub idle_timeout: Option<NonZeroU32>,
    /// Seconds allowed for recovery, counted from the first failure.
    pub recovery_window: Option<NonZeroU32>,
    /// Longest delay between attempts, in seconds.
    pub max_retry_delay: Option<NonZeroU32>,
    /// Whether keep-alive frames postpone the stall.
    pub count_keep_alive: Option<bool>,
    /// Chat Completions field of the output cap; absent follows the endpoint.
    pub output_limit_field: Option<OutputLimitField>,
    /// Whether Chat Completions requests ask for usage in the stream.
    pub stream_usage: Option<bool>,
    /// Whether Chat Completions requests carry the reasoning the server returned earlier;
    /// absent means yes for `openai-compatible` connections.
    pub replay_reasoning: Option<bool>,
    /// Whether Responses requests ask for reasoning summaries.
    pub reasoning_summaries: Option<bool>,
}

/// The Chat Completions field that carries the output cap.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum OutputLimitField {
    MaxCompletionTokens,
    MaxTokens,
}

/// Provider family that determines transport quirks and credential handling.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum ProviderKind {
    #[serde(rename = "openai")]
    OpenAi,
    #[serde(rename = "openai-compatible")]
    OpenAiCompatible,
    #[serde(rename = "yandex-ai-studio")]
    YandexAiStudio,
    Ollama,
    LlamaCpp,
}

impl ProviderKind {
    /// Server root for a local provider; its adapter adds the API path.
    pub fn local_default_base_url(self) -> Option<&'static str> {
        match self {
            Self::Ollama => Some("http://127.0.0.1:11434"),
            Self::LlamaCpp => Some("http://127.0.0.1:8080"),
            _ => None,
        }
    }

    /// Local providers only support their designated wire protocol.
    pub fn local_protocol(self) -> Option<Protocol> {
        match self {
            Self::Ollama => Some(Protocol::OllamaNative),
            Self::LlamaCpp => Some(Protocol::ChatCompletions),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum Protocol {
    #[default]
    ChatCompletions,
    Responses,
    OllamaNative,
}

/// Настроенная стратегия при изменении основы редактирования.
#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum EditConflictStrategy {
    /// Отклонять правку, если основа устарела.
    #[default]
    Strict,
    /// Разрешать объединение однозначно независимых изменений.
    AutoMerge,
}

/// Формат правок, настроенный для модели.
#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum EditFormat {
    /// Точная замена фрагментов исходного текста.
    #[default]
    Exact,
    /// Замена строк по выданным при чтении меткам Hashline.
    Hashline,
}

/// Модель и её метаданные; параметры подключения хранятся в `ProviderConfig`.
#[derive(Clone, Debug)]
pub struct ModelConfig {
    pub vision: Option<bool>,
    /// Explicit default for requests using this model; absent leaves the provider default.
    pub reasoning_effort: Option<agentor_protocol::ReasoningEffort>,
    /// Explicit capability list, used in place of catalog metadata when present.
    pub reasoning_efforts: Option<Vec<agentor_protocol::ReasoningEffort>>,
    pub deepseek_thinking: bool,
    pub require_responses_state: bool,
    /// Имя подключения в `[providers]`.
    pub provider_name: String,
    /// Локальное имя: псевдоним или полный ID сервера.
    pub alias: String,
    /// Идентификатор модели, используемый сервером.
    pub id: String,
    /// Настроенный размер контекстного окна в токенах, если известен.
    pub context_window: Option<NonZeroU32>,
    /// Настроенный предел ответа в токенах. При загрузке должен быть меньше
    /// размера контекстного окна, если указаны оба значения.
    pub max_output_tokens: Option<NonZeroU32>,
    /// Sampling temperature; absent leaves the provider default.
    pub temperature: Option<f32>,
    /// Nucleus sampling mass; absent leaves the provider default.
    pub top_p: Option<f32>,
}

#[derive(Clone, Debug)]
pub(crate) struct ModelEntry {
    pub model: ModelConfig,
    pub edit_format: EditFormat,
    /// An implicit reference initially uses its alias as a provisional ID.
    pub needs_catalog_id: bool,
}

/// Ровно один источник ключа, заданный провайдеру в TOML.
#[derive(Clone)]
pub enum ApiKeySource {
    Anonymous,
    Disconnected,
    Stored {
        account: String,
        id: String,
    },
    /// Имя переменной окружения.
    Env(String),
    /// Значение из TOML. Форматирование `Debug` скрывает его.
    Inline(Arc<str>),
}

impl fmt::Debug for ApiKeySource {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Anonymous => formatter.write_str("Anonymous"),
            Self::Disconnected => formatter.write_str("Disconnected"),
            Self::Stored { account, .. } => formatter.debug_tuple("Stored").field(account).finish(),
            Self::Env(name) => formatter.debug_tuple("Env").field(name).finish(),
            Self::Inline(_) => formatter.write_str("Inline(<redacted>)"),
        }
    }
}

/// Декларативный профиль с выбранной моделью и текстом инструкций.
#[derive(Clone)]
pub struct AgentProfile {
    model: Option<Arc<ModelEntry>>,
    instructions: String,
}

impl AgentProfile {
    pub(crate) fn new(model: Option<Arc<ModelEntry>>, instructions: String) -> Self {
        Self {
            model,
            instructions,
        }
    }

    /// `None` означает `model = "current"`: модель выбирает вызывающий контекст.
    pub fn model(&self) -> Option<&ModelConfig> {
        self.model_entry().map(|(model, _)| model)
    }

    pub fn model_entry(&self) -> Option<(&ModelConfig, EditFormat)> {
        self.model
            .as_ref()
            .map(|entry| (&entry.model, entry.edit_format))
    }

    /// Возвращает текст из TOML. Строка не интерпретируется как путь к файлу.
    pub fn instructions(&self) -> &str {
        &self.instructions
    }
}

impl fmt::Debug for AgentProfile {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("AgentProfile")
            .field("model", &self.model_entry())
            .finish_non_exhaustive()
    }
}

impl Config {
    /// Validate a prospective global configuration before replacing the file.
    pub fn validate_text(path: &Path, text: &str) -> Result<Self, ConfigError> {
        input::parse(path, text)
    }
    /// Читает и проверяет явно указанный TOML и, если настроен, файл инструкций.
    /// Не ищет конфигурацию в проекте и не обращается к окружению.
    /// Путь к инструкциям разрешается относительно каталога указанного TOML
    /// по обычным правилам файловой системы, включая `..` и символические ссылки.
    pub fn load(path: impl AsRef<Path>) -> Result<Self, ConfigError> {
        let path = path.as_ref();
        let contents = fs::read_to_string(path).map_err(|source| ConfigError::Read {
            path: path.to_owned(),
            source,
        })?;

        input::parse(path, &contents)
    }

    /// Загружает пользовательский TOML из `home/.config/agentor`, затем два
    /// проектных слоя от ближайшего предка `directory` с `.git` или `.agentor`.
    /// При отсутствии маркера используется `directory`. Проектные файлы не могут
    /// определять провайдеров. `directory` должен быть абсолютным существующим
    /// каталогом; Git и окружение загрузчик не использует.
    pub fn discover(home: Option<&Path>, directory: &Path) -> Result<Self, ConfigError> {
        layers::load(home, directory)
    }

    pub(crate) fn new(
        models: BTreeMap<String, Arc<ModelEntry>>,
        default_model: Option<String>,
        prompts: crate::prompt::Prompts,
        edit_conflict_strategy: EditConflictStrategy,
        environment_control: agentor_protocol::ControlMode,
        providers: BTreeMap<String, ProviderConfig>,
        agent_profiles: BTreeMap<String, AgentProfile>,
    ) -> Self {
        Self {
            models,
            default_model,
            prompts: Arc::new(prompts),
            edit_conflict_strategy,
            environment_control,
            context_policy: Default::default(),
            web_search: Default::default(),
            providers,
            agent_profiles,
        }
    }

    /// Configured provider/alias references, including models without a profile.
    pub fn models(&self) -> impl Iterator<Item = &str> {
        self.models
            .iter()
            .filter(|(_, entry)| self.is_connected(&entry.model))
            .map(|(key, _)| key.as_str())
    }

    pub fn model(&self, reference: &str) -> Option<(&ModelConfig, EditFormat)> {
        self.models
            .get(reference)
            .filter(|entry| self.is_connected(&entry.model))
            .map(|entry| (&entry.model, entry.edit_format))
    }

    fn is_connected(&self, model: &ModelConfig) -> bool {
        !matches!(
            self.providers[&model.provider_name].api_key,
            ApiKeySource::Disconnected
        )
    }

    pub fn default_model(&self) -> Option<&ModelConfig> {
        self.model(self.default_model.as_deref()?).map(|m| m.0)
    }

    /// Defaults for contexts that do not have a current conversation.
    pub fn default_or_single_model(&self) -> Option<(&ModelConfig, EditFormat)> {
        if let Some(model) = self
            .default_model
            .as_deref()
            .and_then(|key| self.model(key))
        {
            return Some(model);
        }
        let mut models = self.models();
        let key = models.next()?;
        (models.next().is_none()).then(|| self.model(key)).flatten()
    }

    pub fn providers(&self) -> &BTreeMap<String, ProviderConfig> {
        &self.providers
    }

    pub fn provider(&self, name: &str) -> Option<&ProviderConfig> {
        self.providers.get(name)
    }

    /// Resolve `(provider name, alias, remote ID)` rows supplied by provider adapters.
    /// Explicit local model declarations win collisions; the first catalog row for an
    /// otherwise undeclared alias wins. `enrich` fills model metadata, not its identity.
    pub fn with_catalog(
        &self,
        entries: impl IntoIterator<Item = (String, String, String)>,
        mut enrich: impl FnMut(&mut ModelConfig),
    ) -> Self {
        let mut next = self.clone();
        for (name, alias, id) in entries {
            if !self.providers.contains_key(&name) {
                continue;
            }
            let key = format!("{name}/{alias}");
            if let Some(entry) = next.models.get_mut(&key) {
                if entry.needs_catalog_id {
                    let entry = Arc::make_mut(entry);
                    entry.model.id = id;
                    entry.needs_catalog_id = false;
                }
            } else {
                next.models.insert(
                    key,
                    Arc::new(ModelEntry {
                        model: ModelConfig {
                            vision: None,
                            reasoning_effort: None,
                            reasoning_efforts: None,
                            deepseek_thinking: false,
                            require_responses_state: false,
                            provider_name: name,
                            alias,
                            id,
                            context_window: None,
                            max_output_tokens: None,
                            temperature: None,
                            top_p: None,
                        },
                        edit_format: EditFormat::Exact,
                        needs_catalog_id: false,
                    }),
                );
            }
        }
        for entry in next.models.values_mut() {
            enrich(&mut Arc::make_mut(entry).model);
        }
        for profile in next.agent_profiles.values_mut() {
            if let Some(model) = profile.model() {
                profile.model =
                    Some(next.models[&format!("{}/{}", model.provider_name, model.alias)].clone());
            }
        }
        next
    }

    /// Ищет профиль по точному имени с учётом регистра, без модели по умолчанию.
    pub fn agent_profile(&self, name: &str) -> Option<&AgentProfile> {
        self.agent_profiles.get(name)
    }

    /// Перечисляет проверенные именованные профили по возрастанию точных имён.
    pub fn agent_profiles(&self) -> impl Iterator<Item = (&str, &AgentProfile)> {
        self.agent_profiles
            .iter()
            .map(|(name, profile)| (name.as_str(), profile))
    }

    /// Возвращает текст, загруженный при чтении TOML, без дополнительного I/O.
    pub fn prompt_override(&self) -> Option<&PromptOverride> {
        self.prompts.base.as_ref()
    }

    /// Additional files in declaration order followed by the selected model's instructions.
    pub fn prompt_additions(&self, model: &ModelConfig) -> impl Iterator<Item = &str> {
        let key = format!("{}/{}", model.provider_name, model.alias);
        self.prompts
            .files
            .iter()
            .chain(self.prompts.models.get(&key))
            .map(String::as_str)
    }

    /// Whether workspace sessions should discover AGENTS.md at startup.
    pub fn agents_md(&self) -> bool {
        self.prompts.agents_md
    }

    /// Whether workspace sessions should discover Claude instruction files.
    pub fn claude_md(&self) -> bool {
        self.prompts.claude_md
    }

    pub(crate) fn with_context_policy(mut self, policy: agentor_protocol::ContextPolicy) -> Self {
        self.context_policy = policy;
        self
    }

    pub(crate) fn with_web_search(mut self, web_search: WebSearchConfig) -> Self {
        self.web_search = web_search;
        self
    }

    /// Возвращает `[web_search]`. Значение приходит только из пользовательского файла
    /// или явного `--config`.
    pub fn web_search(&self) -> &WebSearchConfig {
        &self.web_search
    }

    /// Возвращает проверенную секцию `[context]`; незаданные поля имеют значения по умолчанию.
    pub fn context_policy(&self) -> agentor_protocol::ContextPolicy {
        self.context_policy
    }

    /// Возвращает `[environment_control].mode` или `Inspect`, если поле не задано.
    /// Значение приходит только из пользовательского файла или явного `--config`.
    pub fn environment_control(&self) -> agentor_protocol::ControlMode {
        self.environment_control
    }

    /// Ключи подключённых моделей того же подключения, что и `model`: только
    /// они могут быть целью разового выбора.
    pub fn connection_models(&self, model: &ModelConfig) -> Vec<String> {
        self.models
            .iter()
            .filter(|(_, entry)| {
                entry.model.provider_name == model.provider_name && self.is_connected(&entry.model)
            })
            .map(|(key, _)| key.clone())
            .collect()
    }

    /// Возвращает `[defaults].edit_conflict_strategy` или `Strict`, если поле не задано.
    pub fn edit_conflict_strategy(&self) -> EditConflictStrategy {
        self.edit_conflict_strategy
    }

    /// Возвращает `edit_format` модели по умолчанию или `Exact`, если поле не задано.
    pub fn edit_format(&self) -> EditFormat {
        self.default_model
            .as_deref()
            .and_then(|key| self.model(key))
            .map(|m| m.1)
            .unwrap_or_default()
    }
}
