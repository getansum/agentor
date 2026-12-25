//! Загрузка конфигурации Agentor из одного TOML или из личного и проектных слоёв.
//!
//! ```toml
//! [defaults]
//! model = "opencodex/primary"
//!
//! [providers.opencodex]
//! type = "openai-compatible"
//! base_url = "http://localhost:8000/v1"
//! api_key_env = "OPENCODEX_API_KEY"
//!
//! [providers.opencodex.models.primary]
//! id = "example-primary"
//!
//! [agents.reviewer]
//! model = "opencodex/primary"
//! instructions = "Проверь изменения на регрессии."
//! ```
//! Вместо `api_key_env` можно задать `api_key` в личном или явно выбранном TOML.
//! В автоматически загружаемых проектных файлах секция `providers` запрещена.
//!
//! Секция `[agents]` необязательна. Для каждого профиля обязательны `model`
//! (точная ссылка `провайдер/псевдоним`, с учётом регистра) и `instructions`
//! (строка TOML хотя бы с одним непробельным символом, можно многострочная). Имя профиля не должно
//! быть пустым, содержать `/` или управляющие символы либо начинаться или
//! заканчиваться пробельным символом. Инструкции профиля не загружаются из файла.
//!
//! Необязательная секция `[prompts]` с `system` заменяет системный текст целиком.
//! Вместо неё можно заменить группы `coding`, `interaction` или их отдельные
//! части (например, `validation`, `final_answer`) в `[prompts.sections]`.
//! `prompts.files` добавляет файлы по порядку. Пути отсчитываются от каталога TOML.
//! Необязательное поле `[defaults].edit_conflict_strategy` принимает `"strict"`
//! (по умолчанию) или `"auto-merge"`.
//! Необязательное поле `edit_format` в таблице модели принимает `"exact"`
//! (по умолчанию) или `"hashline"`.

mod config;
mod error;
mod input;
mod layers;
mod prompt;
mod yandex;

pub use config::{
    AgentProfile, ApiKeySource, Config, EditConflictStrategy, EditFormat, ModelConfig,
    OutputLimitField, Protocol, ProviderConfig, ProviderKind, TransportConfig, WebSearchConfig,
};
pub use error::{ConfigError, PromptFileError};
pub use layers::project_root;
pub use prompt::{PromptOverride, PromptSection, project_instructions, read_project_instructions};
pub use yandex::YandexConfig;

#[cfg(test)]
mod tests;
