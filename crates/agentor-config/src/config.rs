use std::{collections::BTreeMap, fmt, fs, num::NonZeroU32, path::Path, sync::Arc};

use serde::Deserialize;
use url::Url;

use crate::{ConfigError, PromptOverride, input, layers};

/// Проверенная конфигурация с разрешёнными ссылками на модели.
#[derive(Debug)]
pub struct Config {
    models: BTreeMap<String, (ModelConfig, EditFormat)>,
    default_model: ModelConfig,
    prompts: crate::prompt::Prompts,
    edit_conflict_strategy: EditConflictStrategy,
    edit_format: EditFormat,
    agent_profiles: BTreeMap<String, AgentProfile>,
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
#[derive(Debug)]
pub struct ModelConfig {
    /// Имя подключения в `[providers]`.
    pub provider_name: String,
    /// Псевдоним модели в таблице `models` подключения.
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
}

/// Ровно один источник ключа, заданный провайдеру в TOML.
#[derive(Clone)]
pub enum ApiKeySource {
    /// Имя переменной окружения.
    Env(String),
    /// Значение из TOML. Форматирование `Debug` скрывает его.
    Inline(Arc<str>),
}

impl fmt::Debug for ApiKeySource {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Env(name) => formatter.debug_tuple("Env").field(name).finish(),
            Self::Inline(_) => formatter.write_str("Inline(<redacted>)"),
        }
    }
}

/// Декларативный профиль с выбранной моделью и текстом инструкций.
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
        default_model: ModelConfig,
        prompts: crate::prompt::Prompts,
        edit_conflict_strategy: EditConflictStrategy,
        edit_format: EditFormat,
        agent_profiles: BTreeMap<String, AgentProfile>,
    ) -> Self {
        Self {
            models,
            default_model,
            prompts,
            edit_conflict_strategy,
            edit_format,
            agent_profiles,
        }
    }

    /// Configured provider/alias references, including models without a profile.
    pub fn models(&self) -> impl Iterator<Item = &str> {
        self.models.keys().map(String::as_str)
    }

    pub fn model(&self, reference: &str) -> Option<(&ModelConfig, EditFormat)> {
        self.models
            .get(reference)
            .map(|(model, format)| (model, *format))
    }

    pub fn default_model(&self) -> &ModelConfig {
        &self.default_model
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

    /// Возвращает `[defaults].edit_conflict_strategy` или `Strict`, если поле не задано.
    pub fn edit_conflict_strategy(&self) -> EditConflictStrategy {
        self.edit_conflict_strategy
    }

    /// Возвращает `edit_format` модели по умолчанию или `Exact`, если поле не задано.
    pub fn edit_format(&self) -> EditFormat {
        self.edit_format
    }
}
