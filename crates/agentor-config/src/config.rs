use std::{collections::BTreeMap, fmt, fs, num::NonZeroU32, path::Path, sync::Arc};

use serde::Deserialize;
use url::Url;

use crate::{ConfigError, PromptOverride, input, layers};

/// Проверенная конфигурация с разрешёнными ссылками на модели.
#[derive(Clone, Debug)]
pub struct Config {
    providers: BTreeMap<String, ProviderConfig>,
    models: BTreeMap<String, (ModelConfig, EditFormat)>,
    default_model: Option<String>,
    prompts: Arc<crate::prompt::Prompts>,
    edit_conflict_strategy: EditConflictStrategy,
    agent_profiles: BTreeMap<String, AgentProfile>,
}

#[derive(Clone, Debug)]
pub struct ProviderConfig {
    pub kind: ProviderKind,
    pub protocol: Protocol,
    pub discovery: bool,
    pub base_url: Url,
    pub api_key: ApiKeySource,
    pub yandex: Option<YandexConfig>,
}

/// Provider family that determines transport quirks and credential handling.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum ProviderKind {
    #[serde(rename = "openai")]
    OpenAi,
    #[serde(rename = "openai-compatible", alias = "opencodex")]
    OpenAiCompatible,
    #[serde(rename = "yandex-ai-studio")]
    YandexAiStudio,
}

/// Yandex AI Studio settings shared by every model of a provider.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct YandexConfig {
    pub folder_id: Arc<str>,
    pub yc_profile: Option<Arc<str>>,
}

impl ProviderConfig {
    fn model_alias(&self, id: &str) -> String {
        if self.kind != ProviderKind::YandexAiStudio {
            return id.to_owned();
        }
        let Some(folder) = self.yandex.as_ref().map(|y| y.folder_id.as_ref()) else {
            return id.to_owned();
        };
        let prefix = format!("gpt://{folder}/");
        id.strip_prefix(&prefix)
            .and_then(|rest| rest.strip_suffix("/latest").or(Some(rest)))
            .filter(|alias| !alias.is_empty())
            .map_or_else(|| id.to_owned(), str::to_owned)
    }
}

#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum Protocol {
    #[default]
    ChatCompletions,
    Responses,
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

/// Модель и параметры её OpenAI-совместимого подключения.
#[derive(Clone, Debug)]
pub struct ModelConfig {
    pub vision: Option<bool>,
    pub protocol: Protocol,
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
    pub base_url: Url,
    /// Источник авторизации. Переменная окружения не читается при загрузке.
    pub api_key: ApiKeySource,
    /// Yandex AI Studio routing data copied from the provider.
    pub yandex: Option<YandexConfig>,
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
    model: ModelConfig,
    edit_format: EditFormat,
    instructions: String,
}

impl AgentProfile {
    pub(crate) fn new(model: ModelConfig, edit_format: EditFormat, instructions: String) -> Self {
        Self {
            model,
            edit_format,
            instructions,
        }
    }

    /// Возвращает модель, на которую ссылается профиль.
    pub fn model(&self) -> &ModelConfig {
        &self.model
    }

    /// Возвращает `edit_format` модели профиля или `Exact`, если поле не задано.
    pub fn edit_format(&self) -> EditFormat {
        self.edit_format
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
            .field("model", &self.model)
            .field("edit_format", &self.edit_format)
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
        models: BTreeMap<String, (ModelConfig, EditFormat)>,
        default_model: Option<String>,
        prompts: crate::prompt::Prompts,
        edit_conflict_strategy: EditConflictStrategy,
        providers: BTreeMap<String, ProviderConfig>,
        agent_profiles: BTreeMap<String, AgentProfile>,
    ) -> Self {
        Self {
            models,
            default_model,
            prompts: Arc::new(prompts),
            edit_conflict_strategy,
            providers,
            agent_profiles,
        }
    }

    /// Configured provider/alias references, including models without a profile.
    pub fn models(&self) -> impl Iterator<Item = &str> {
        self.models
            .iter()
            .filter(|(_, (m, _))| !matches!(m.api_key, ApiKeySource::Disconnected))
            .map(|(key, _)| key.as_str())
    }

    pub fn model(&self, reference: &str) -> Option<(&ModelConfig, EditFormat)> {
        self.models
            .get(reference)
            .filter(|(m, _)| !matches!(m.api_key, ApiKeySource::Disconnected))
            .map(|(model, format)| (model, *format))
    }

    pub fn default_model(&self) -> Option<&ModelConfig> {
        self.model(self.default_model.as_deref()?).map(|m| m.0)
    }

    pub fn providers(&self) -> &BTreeMap<String, ProviderConfig> {
        &self.providers
    }

    /// A configuration-safe alias for a model discovered from the provider.
    /// Yandex AI Studio exposes canonical `gpt://<folder>/<slug>/latest` ids,
    /// which cannot be used as `provider/model` keys because of the empty
    /// segment after `gpt://`.
    pub fn model_alias(&self, provider: &str, id: &str) -> String {
        self.providers
            .get(provider)
            .map_or_else(|| id.to_owned(), |p| p.model_alias(id))
    }

    /// Build a fresh snapshot from the original declarations. Aliases win collisions.
    pub fn with_catalog(
        &self,
        ids: impl IntoIterator<Item = (String, String)>,
        mut enrich: impl FnMut(&mut ModelConfig),
    ) -> Self {
        let mut next = self.clone();
        for (name, id) in ids {
            let Some(p) = self.providers.get(&name) else {
                continue;
            };
            let alias = p.model_alias(&id);
            let key = format!("{name}/{alias}");
            if let Some((model, _)) = next.models.get_mut(&key) {
                // A default or profile reference resolved before discovery has
                // no explicit server id yet. Fill it once the catalog answers.
                if model.id == model.alias {
                    model.id = id;
                    model.yandex = p.yandex.clone();
                }
            } else {
                next.models.insert(
                    key,
                    (
                        ModelConfig {
                            vision: None,
                            protocol: p.protocol,
                            provider_name: name,
                            alias,
                            id,
                            context_window: None,
                            max_output_tokens: None,
                            base_url: p.base_url.clone(),
                            api_key: p.api_key.clone(),
                            yandex: p.yandex.clone(),
                        },
                        EditFormat::Exact,
                    ),
                );
            }
        }
        for (model, _) in next.models.values_mut() {
            enrich(model);
        }
        for profile in next.agent_profiles.values_mut() {
            enrich(&mut profile.model);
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
