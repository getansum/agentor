use std::fmt;

use serde::{Deserialize, Serialize, Serializer};
use thiserror::Error;

fn is_false(value: &bool) -> bool {
    !*value
}

/// Регистрозависимый идентификатор шага, уникальный в пределах графа.
/// В Serde представлен строкой; при чтении проверяется её содержимое.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Deserialize)]
#[serde(try_from = "String")]
pub struct StepId(String);

impl Serialize for StepId {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl StepId {
    /// Создаёт ID из непустой строки без пробельных и управляющих символов.
    pub fn new(value: impl Into<String>) -> Result<Self, InvalidStepId> {
        Self::try_from(value.into())
    }

    /// Возвращает исходную строку без преобразований.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for StepId {
    type Error = InvalidStepId;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        if value.is_empty()
            || value
                .chars()
                .any(|ch| ch.is_whitespace() || ch.is_control())
        {
            return Err(InvalidStepId { value });
        }
        Ok(Self(value))
    }
}

impl fmt::Display for StepId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Ошибка формата ID шага или ссылки на зависимость.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[error("step ID must be nonempty and contain no whitespace or control characters: {value:?}")]
pub struct InvalidStepId {
    /// Строка, которую не удалось преобразовать в ID.
    pub value: String,
}

/// Входное определение сценария, соответствующее схеме TOML.
/// После десериализации передайте его в [`crate::Workflow::new`] для проверки графа.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkflowSpec {
    /// Секция `[workflow]`.
    pub workflow: WorkflowMetadata,
    /// Записи `[[steps]]` в порядке объявления.
    pub steps: Vec<StepSpec>,
}

/// Метаданные сценария.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkflowMetadata {
    /// Имя сценария.
    pub name: String,
}

/// Декларативное описание одного шага.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StepSpec {
    /// Уникальный ID шага.
    pub id: StepId,
    /// Имя профиля агента. Его разрешает вызывающий код.
    pub agent: String,
    /// Шаблон промпта в исходном виде.
    pub prompt: String,
    /// Разрешает локальные инструменты чтения при явном запуске в этом режиме.
    /// Автор допускает повтор запроса и чтений, если результат шага не сохранён.
    #[serde(default, skip_serializing_if = "is_false")]
    pub read_only_tools: bool,
    /// Independent helper profile, without tools or recursive delegation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delegate: Option<String>,
    /// One fixed operator-approved call, never constructed by a model.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mcp: Option<McpStep>,
    /// ID шагов, которые должны успешно завершиться до начала этого шага.
    #[serde(default)]
    pub depends_on: Vec<StepId>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct McpStep {
    pub server: String,
    pub tool: String,
    /// Static JSON object (also works in TOML workflows).
    pub arguments: String,
}
