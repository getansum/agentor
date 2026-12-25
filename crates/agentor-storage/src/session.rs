use thiserror::Error;

/// Назначаемое вызывающим кодом непустое имя сессии.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct SessionId(String);

/// Пустое имя сессии или имя с нулевым символом.
#[derive(Clone, Copy, Debug, Eq, Error, PartialEq)]
#[error("session ID must be nonempty and must not contain NUL")]
pub struct InvalidSessionId;

impl SessionId {
    /// Принимает UTF-8 без нулевых символов. Регистр и пробелы значимы.
    pub fn new(id: impl Into<String>) -> Result<Self, InvalidSessionId> {
        let id = id.into();
        if id.is_empty() || id.contains('\0') {
            return Err(InvalidSessionId);
        }
        Ok(Self(id))
    }

    /// Возвращает исходный ключ без нормализации.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}
