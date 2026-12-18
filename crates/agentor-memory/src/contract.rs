use thiserror::Error;

/// Назначаемый вызывающим кодом ключ записи внутри одной области.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct MemoryId(String);

impl MemoryId {
    /// Принимает непустой ключ без NUL. Регистр и пробелы значимы.
    pub fn new(id: impl Into<String>) -> Result<Self, MemoryError> {
        let id = id.into();
        if id.is_empty() || id.contains('\0') {
            return Err(MemoryError::InvalidMemoryId);
        }
        Ok(Self(id))
    }

    /// Исходное значение ключа.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Стабильный ключ, которым вызывающий код обозначает часть области.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct ScopeId(String);

impl ScopeId {
    /// Принимает непустой ключ без NUL. Регистр и пробелы значимы.
    pub fn new(id: impl Into<String>) -> Result<Self, MemoryError> {
        let id = id.into();
        if id.is_empty() || id.contains('\0') {
            return Err(MemoryError::InvalidScopeId);
        }
        Ok(Self(id))
    }

    /// Исходное значение ключа.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Точная область видимости личной записи. Каждая область независима:
/// например, поиск по проекту не включает записи его рабочих деревьев.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub enum MemoryScope {
    /// Общие предпочтения пользователя этой локальной базы.
    User,
    /// Личные записи о конкретном проекте.
    Project(ScopeId),
    /// Рабочее дерево внутри проекта.
    Worktree { project: ScopeId, worktree: ScopeId },
    /// Записи о работе конкретной команды.
    Team(ScopeId),
    /// Именованный агент внутри проекта.
    Agent { project: ScopeId, agent: ScopeId },
}

/// Что послужило основанием для записи.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MemorySource {
    /// Явное указание пользователя.
    User,
    /// Наблюдение по коду.
    Code,
    /// Неподтверждённая гипотеза.
    Hypothesis,
}

impl MemorySource {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::User => "user",
            Self::Code => "code",
            Self::Hypothesis => "hypothesis",
        }
    }
}

/// Сведения об источнике факта, предоставляемые вызывающим кодом.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Provenance {
    pub source: MemorySource,
    /// Необязательная ссылка на источник, например путь или ключ сообщения.
    pub reference: Option<String>,
    /// Время фиксации факта в миллисекундах с начала эпохи Unix (UTC).
    pub recorded_at_unix_ms: i64,
}

/// Личная запись. Пара области и ключа идентифицирует запись при правке.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MemoryEntry {
    pub scope: MemoryScope,
    pub id: MemoryId,
    pub text: String,
    pub provenance: Provenance,
}

/// Результат применения автоматического наблюдения по ключу темы.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AutomaticOutcome {
    /// Записана новая тема.
    Inserted,
    /// Новое явное указание пользователя заменило автоматическую запись темы.
    Updated,
    /// Такой текст и источник уже сохранены; исходная запись не переписана.
    Unchanged,
    /// Тот же текст уже сохранён под другим ключом в этой области.
    Duplicate,
    /// Ключ защищён ручной записью, правкой, удалением или приоритетом источника.
    Protected,
    /// Наблюдение уже обработано либо его время не новее принятого наблюдения.
    Stale,
    /// Автоматическая запись для этой области отключена.
    Disabled,
}

/// Результат условной правки существующей записи.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MemoryUpdateOutcome {
    /// Текст и происхождение сохранены.
    Updated,
    /// В указанной области нет записи с таким ID.
    NotFound,
    /// Запись существует, но её текст или происхождение отличается от ожидаемого.
    Conflict,
}

/// Результат условного удаления записи.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MemoryDeleteOutcome {
    /// Запись удалена.
    Deleted,
    /// В указанной области нет записи с таким ID.
    NotFound,
    /// Запись существует, но её текст или происхождение отличается от ожидаемого.
    Conflict,
}

/// Ошибка контракта или локальной базы памяти.
#[derive(Debug, Error)]
pub enum MemoryError {
    #[error(
        "capture requires a stable turn identifier and candidates from one scope with source references"
    )]
    InvalidCapture,
    #[error("memory storage requires a persistent database path")]
    InvalidPath,
    #[error("memory ID must be nonempty and must not contain NUL")]
    InvalidMemoryId,
    #[error("memory scope ID must be nonempty and must not contain NUL")]
    InvalidScopeId,
    #[error("memory text must contain non-whitespace text and must not contain NUL")]
    InvalidText,
    #[error("a memory entry with the same ID or text already exists in this scope")]
    DuplicateEntry,
    #[error("consolidation requires two different memory IDs")]
    SameConsolidationEntry,
    #[error("consolidation can only retire model observations outside the user scope")]
    ProtectedConsolidationEntry,
    #[error("database does not belong to Agentor memory storage")]
    NotMemoryDatabase,
    #[error("unsupported memory database schema version: {found}")]
    UnsupportedSchemaVersion { found: i32 },
    #[error("memory database error: {0}")]
    Sqlite(#[from] rusqlite::Error),
}
