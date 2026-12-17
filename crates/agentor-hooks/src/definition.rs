use std::error::Error;
use std::fmt;

use crate::event::{Event, ProjectPath};

/// Регистрозависимый идентификатор определения, уникальный в реестре.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct HookId(String);

impl HookId {
    /// Создаёт ID из непустой строки без пробельных и управляющих символов.
    pub fn new(value: impl Into<String>) -> Result<Self, InvalidHookId> {
        let value = value.into();
        if value.is_empty()
            || value
                .chars()
                .any(|ch| ch.is_whitespace() || ch.is_control())
        {
            return Err(InvalidHookId { value });
        }
        Ok(Self(value))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for HookId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InvalidHookId {
    pub value: String,
}

impl fmt::Display for InvalidHookId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "invalid hook ID: {:?}", self.value)
    }
}

impl Error for InvalidHookId {}

/// Область записи внутри текущего проекта.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WriteScope {
    Any,
    /// Включает сам путь и его потомков; сопоставляет цель по компонентам.
    Under(ProjectPath),
}

impl WriteScope {
    pub(crate) fn matches(&self, path: &ProjectPath) -> bool {
        match self {
            Self::Any => true,
            Self::Under(prefix) => path.as_path().starts_with(prefix.as_path()),
        }
    }
}

/// Событие и область, интересующие наблюдателя.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Observation {
    BeforeWrite(WriteScope),
    AfterWrite(WriteScope),
    TaskFinished,
}

impl Observation {
    pub(crate) fn matches(&self, event: &Event) -> bool {
        match (self, event) {
            (Self::BeforeWrite(scope), Event::BeforeWrite(path))
            | (Self::AfterWrite(scope), Event::AfterWrite(path)) => scope.matches(path),
            (Self::TaskFinished, Event::TaskFinished) => true,
            _ => false,
        }
    }
}

/// Декларативное действие, которое реестр учитывает при выборе.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HookAction {
    Observe(Observation),
    /// Дополнительный запрет для события до записи.
    DenyWrite {
        scope: WriteScope,
        reason: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HookDefinition {
    pub id: HookId,
    /// Меньшее значение применяется раньше; при равенстве используется ID.
    pub priority: i32,
    pub action: HookAction,
}
