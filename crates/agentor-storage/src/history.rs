use thiserror::Error;

/// Назначаемый вызывающим кодом ключ логической операции, уникальный в базе журнала.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct ChangeSetId(String);

impl ChangeSetId {
    /// Принимает непустую строку UTF-8 без NUL. Регистр и пробелы значимы.
    pub fn new(id: impl Into<String>) -> Result<Self, FileHistoryError> {
        Ok(Self(history_key(id, FileHistoryError::InvalidChangeSetId)?))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Происхождение подтверждённого пакета изменений.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ChangeSetOrigin {
    /// Обычная запись без связи с Undo или Redo.
    Original,
    /// Отмена ранее записанного пакета того же рабочего дерева.
    Undo { source: ChangeSetId },
    /// Повтор изменений посредством обращения фактически записанного Undo.
    Redo { undo: ChangeSetId },
}

/// Стабильный ключ рабочего дерева, назначаемый вызывающим кодом.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct HistoryWorkspaceId(String);

impl HistoryWorkspaceId {
    /// Принимает непустую строку UTF-8 без NUL. Регистр и пробелы значимы.
    pub fn new(id: impl Into<String>) -> Result<Self, FileHistoryError> {
        Ok(Self(history_key(id, FileHistoryError::InvalidWorkspaceId)?))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Текстовый ключ пути в рабочем дереве.
///
/// Вызывающий код выбирает единое представление пути при записи и запросах.
/// Журнал не обращается к файловой системе и сравнивает ключи буквально.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct HistoryPath(String);

impl HistoryPath {
    /// Принимает непустую строку UTF-8 без NUL. Регистр и пробелы значимы.
    pub fn new(path: impl Into<String>) -> Result<Self, FileHistoryError> {
        Ok(Self(history_key(path, FileHistoryError::InvalidFilePath)?))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Непрозрачная ссылка на содержимое версии, например хеш снимка.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct FileVersionId(String);

impl FileVersionId {
    /// Принимает непустую строку UTF-8 без NUL. Регистр и пробелы значимы.
    pub fn new(id: impl Into<String>) -> Result<Self, FileHistoryError> {
        Ok(Self(history_key(id, FileHistoryError::InvalidVersionId)?))
    }

    pub(crate) fn from_blake3(hash: blake3::Hash) -> Self {
        Self(hash.to_hex().as_str().to_owned())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

fn history_key(
    value: impl Into<String>,
    error: FileHistoryError,
) -> Result<String, FileHistoryError> {
    let value = value.into();
    if value.is_empty() || value.contains('\0') {
        return Err(error);
    }
    Ok(value)
}

/// Путь и ссылка на версию файла на одной стороне изменения.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FileRevision {
    pub path: HistoryPath,
    pub version: FileVersionId,
}

/// Подтверждённое изменение одного файла. Переименование представлено двумя путями.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum FileChange {
    Created {
        after: FileRevision,
    },
    Modified {
        before: FileRevision,
        after: FileRevision,
    },
    Deleted {
        before: FileRevision,
    },
}

impl FileChange {
    pub fn before(&self) -> Option<&FileRevision> {
        match self {
            Self::Created { .. } => None,
            Self::Modified { before, .. } | Self::Deleted { before } => Some(before),
        }
    }

    pub fn after(&self) -> Option<&FileRevision> {
        match self {
            Self::Deleted { .. } => None,
            Self::Modified { after, .. } | Self::Created { after } => Some(after),
        }
    }
}

/// Строка журнала с ключами операции и рабочего дерева.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RecordedFileChange {
    pub change_set_id: ChangeSetId,
    pub workspace: HistoryWorkspaceId,
    pub change: FileChange,
}

/// Последние записи для одного пути в выбранном рабочем дереве.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RecentFileHistory {
    /// Записи от самой старой из выбранных к самой новой.
    pub entries: Vec<RecordedFileChange>,
    pub coverage: HistoryCoverage,
}

/// Полнота выборки истории пути в выбранном рабочем дереве.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum HistoryCoverage {
    /// Все совпавшие записи вошли в выборку, в том числе если совпадений нет.
    Complete,
    /// Есть совпавшие записи старше выбранных, исключённые лимитом.
    HasOlder,
}

/// Ошибка локального журнала файловых изменений.
#[derive(Debug, Error)]
pub enum FileHistoryError {
    #[error("file history requires a persistent database path")]
    InvalidPath,
    #[error("change set ID must be nonempty and must not contain NUL")]
    InvalidChangeSetId,
    #[error("history workspace ID must be nonempty and must not contain NUL")]
    InvalidWorkspaceId,
    #[error("history file path must be nonempty and must not contain NUL")]
    InvalidFilePath,
    #[error("file version ID must be nonempty and must not contain NUL")]
    InvalidVersionId,
    #[error("database does not belong to Agentor file history")]
    NotHistoryDatabase,
    #[error("unsupported file history database schema version: {found}")]
    UnsupportedSchemaVersion { found: i32 },
    #[error("change set must contain at least one file change")]
    EmptyChangeSet,
    #[error("change set ID is already recorded")]
    DuplicateChangeSet,
    #[error("source change set {source_id:?} is not recorded in this workspace")]
    ChangeSetSourceNotFound { source_id: ChangeSetId },
    #[error("redo source change set {source_id:?} is not an undo")]
    RedoSourceNotUndo { source_id: ChangeSetId },
    #[error("file history contains an invalid change set origin")]
    InvalidStoredOrigin,
    #[error("file history contains an invalid file change")]
    InvalidStoredChange,
    #[error("file history database error: {0}")]
    Sqlite(#[from] rusqlite::Error),
}
