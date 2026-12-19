use thiserror::Error;

/// Назначаемый вызывающим кодом непустой текстовый ключ сессии.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct SessionId(String);

impl SessionId {
    /// Принимает UTF-8 без нулевых символов. Регистр и пробелы значимы.
    ///
    /// Возвращает [`StorageError::InvalidSessionId`] для пустой строки или строки с NUL.
    pub fn new(id: impl Into<String>) -> Result<Self, StorageError> {
        let id = id.into();
        if id.is_empty() || id.contains('\0') {
            return Err(StorageError::InvalidSessionId);
        }
        Ok(Self(id))
    }

    /// Возвращает исходный ключ без нормализации.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Непрозрачный снимок сессии. Версию и смысл байтов определяет вызывающий код.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SessionPayload {
    /// Версия формата содержимого, независимая от версии схемы SQLite.
    /// Хранилище сохраняет любое значение `u32` и возвращает его без изменений.
    pub version: u32,
    /// Полный снимок. Допускаются пустые и произвольные двоичные данные.
    pub bytes: Vec<u8>,
}

/// Ошибка локального хранилища сессий.
#[derive(Debug, Error)]
pub enum StorageError {
    #[error("session unavailable in this workspace or changed by another client")]
    SessionUnavailable,
    #[error(
        "cannot fork a pending question without its operation journal; use the original session or start a new one"
    )]
    ForkPendingQuestion,
    /// Пустой путь, специальное имя SQLite `:memory:` или URI с префиксом `file:`.
    #[error("session storage requires a persistent database path")]
    InvalidPath,
    /// Пустой ключ сессии или ключ с нулевым символом.
    #[error("session ID must be nonempty and must not contain NUL")]
    InvalidSessionId,
    #[error("session title must not be blank")]
    BlankSessionTitle,
    /// Существующая база не принадлежит этому хранилищу.
    #[error("database does not belong to Agentor session storage")]
    NotSessionDatabase,
    /// База принадлежит хранилищу, но её версия схемы не поддерживается.
    #[error("unsupported session database schema version: {found}")]
    UnsupportedSchemaVersion { found: i32 },
    /// Перебор существующей базы превысил предел числа снимков.
    #[error("session database contains more than {limit} snapshots")]
    SessionScanLimitExceeded { limit: u32 },
    #[error("could not read captured diagnostic: {0}")]
    DiagnosticRead(#[source] std::io::Error),
    #[error("diagnostic cursor is past the end of the stream")]
    DiagnosticCursor,
    #[error("retained diagnostic is incomplete or corrupt")]
    DiagnosticCorrupt,
    #[error("saved dialogue changed; start with a fresh page")]
    StaleDialogueCursor,
    #[error("saved dialogue projection is incomplete")]
    IncompleteDialogueProjection,
    /// Ошибка SQLite, включая ошибки доступа, повреждение и истечение ожидания блокировки.
    #[error("session database error: {0}")]
    Sqlite(#[from] rusqlite::Error),
}

impl StorageError {
    /// Only retry an unchanged, conditional write after transient contention or disk exhaustion.
    pub fn retryable_write(&self) -> bool {
        matches!(self, Self::Sqlite(rusqlite::Error::SqliteFailure(error, _)) if matches!(error.code,
            rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked | rusqlite::ErrorCode::DiskFull))
    }
}
