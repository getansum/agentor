use std::path::PathBuf;

use thiserror::Error;

use crate::database::DatabaseOpenError;
use crate::environment::ids::{ConversationId, ObjectId, ProjectId, WorkspaceId};

/// Ошибка хранилища Agentor Environment.
#[derive(Debug, Error)]
pub enum EnvironmentError {
    /// Ожидаемая база отсутствует. Создание среды — явная операция;
    /// открытие не подменяет отсутствующую базу пустой.
    #[error("environment database is missing at {path}; initialize the environment explicitly")]
    MissingDatabase { path: PathBuf },
    /// Среда уже инициализирована; повторная инициализация её не перезаписывает.
    #[error("environment already exists at {path}")]
    AlreadyInitialized { path: PathBuf },
    /// Каталог среды не соответствует раскладке: отсутствует или не является каталогом.
    #[error("environment layout is incomplete or not a directory: {path}")]
    IncompleteLayout { path: PathBuf },
    /// Существующая база не принадлежит хранилищу среды.
    #[error("database does not belong to the Agentor environment")]
    ForeignDatabase,
    /// База принадлежит хранилищу, но её версия схемы не поддерживается.
    #[error("unsupported environment schema version: {found}")]
    UnsupportedSchemaVersion { found: i32 },
    /// Пустой путь, специальное имя SQLite `:memory:` или URI с префиксом `file:`.
    #[error("environment requires a persistent database path")]
    InvalidPath,
    /// Не удалось определить приватный каталог данных пользователя.
    #[error("cannot determine the user data directory for the Agentor environment")]
    NoUserDirectory,
    #[error("project ID must be 1..=64 characters from [A-Za-z0-9_-]")]
    InvalidProjectId,
    #[error("workspace ID must be 1..=64 characters from [A-Za-z0-9_-]")]
    InvalidWorkspaceId,
    #[error("conversation ID must be 1..=64 characters from [A-Za-z0-9_-]")]
    InvalidConversationId,
    #[error("Git reference must be a full reference starting with \"refs/\"")]
    InvalidGitRef,
    #[error("commit ID must be 40..=64 lowercase hexadecimal digits")]
    InvalidCommitId,
    #[error("object ID must be 64 lowercase hexadecimal digits")]
    InvalidObjectId,
    #[error("attempt ID must be 1..=64 characters from [A-Za-z0-9_-]")]
    InvalidAttemptId,
    #[error("session record kind must be 1..=64 characters from [A-Za-z0-9_-]")]
    InvalidRecordKind,
    #[error("session state kind must be 1..=64 characters from [A-Za-z0-9_-]")]
    InvalidStateKind,
    #[error("record payload must be valid JSON")]
    InvalidRecordPayload(#[source] serde_json::Error),
    #[error("state payload must be valid JSON")]
    InvalidStatePayload(#[source] serde_json::Error),
    #[error("record payload must be a JSON object")]
    RecordPayloadNotObject,
    #[error("stored record payload is corrupt")]
    RecordPayloadCorrupt(#[source] serde_json::Error),
    #[error("project name must not be blank")]
    BlankProjectName,
    #[error("project already exists: {id}")]
    DuplicateProject { id: ProjectId },
    #[error("unknown project: {id}")]
    UnknownProject { id: ProjectId },
    /// Путь пуст или содержит недопустимые байты.
    #[error("workspace path is empty or contains invalid characters: {path}")]
    InvalidWorkspacePath { path: PathBuf },
    /// Канонический путь рабочего корня должен быть абсолютным.
    #[error("workspace path is not absolute: {path}")]
    RelativeWorkspacePath { path: PathBuf },
    /// На канонический корень уже есть активная привязка другого корня; копия получает другой ID.
    #[error("canonical path is already bound to another workspace: {path}")]
    WorkspacePathConflict { path: PathBuf },
    /// Перенос корня между проектами в первой версии не выполняется незаметно.
    #[error("workspace already belongs to another project: {workspace}")]
    WorkspaceProjectMismatch { workspace: WorkspaceId },
    #[error("unknown workspace: {workspace}")]
    UnknownWorkspace { workspace: WorkspaceId },
    #[error("conversation title must not be blank")]
    BlankConversationTitle,
    #[error("unknown conversation: {id}")]
    UnknownConversation { id: ConversationId },
    /// В рабочем корне уже есть диалог с таким именем сессии.
    #[error("session already exists in this workspace: {session}")]
    SessionExists { session: String },
    /// Выбранную сессию нельзя убрать из каталога.
    #[error("select another session before deleting this one: {id}")]
    SessionSelected { id: ConversationId },
    /// Диалог захвачен другим процессом или клиентом.
    #[error("conversation is owned by another client: {id}")]
    ConversationBusy { id: ConversationId },
    /// Ожидаемая ревизия не совпадает: токен конкурентного доступа устарел.
    #[error("session revision changed before this write; expected {expected}, found {found}")]
    RevisionConflict { expected: u64, found: u64 },
    /// Настройка изменена после чтения: чужое решение не перетирается.
    #[error("setting changed before this write; expected revision {expected}, found {found}")]
    SettingConflict { expected: u64, found: u64 },
    /// ID операции уже принадлежит другому изменению.
    #[error("operation {operation} already recorded a different change")]
    OperationConflict { operation: String },
    /// Байты под этим ID объекта отличаются от переданных.
    #[error("object {id} already exists with different bytes")]
    ObjectMismatch { id: ObjectId },
    /// Объект существует, но недоступен для чтения.
    #[error("object {id} is unavailable: {source}")]
    ObjectUnavailable {
        id: ObjectId,
        source: std::io::Error,
    },
    /// Объект ссылается на ID, которого нет в `objects/`; ссылка на отсутствующий файл — ошибка.
    #[error("object {id} is missing from the object store")]
    ObjectMissing { id: ObjectId },
    /// Прочитанные байты объекта не соответствуют его ID.
    #[error("object {id} bytes do not match its identifier")]
    ObjectCorrupt { id: ObjectId },
    #[error("environment layout error: {0}")]
    Io(#[from] std::io::Error),
    /// Ошибка SQLite, включая повреждение и истечение ожидания блокировки.
    #[error("environment database error: {0}")]
    Sqlite(#[from] rusqlite::Error),
}

impl From<DatabaseOpenError> for EnvironmentError {
    fn from(error: DatabaseOpenError) -> Self {
        match error {
            DatabaseOpenError::InvalidPath => Self::InvalidPath,
            DatabaseOpenError::ForeignDatabase => Self::ForeignDatabase,
            DatabaseOpenError::UnsupportedSchemaVersion { found } => {
                Self::UnsupportedSchemaVersion { found }
            }
            DatabaseOpenError::Sqlite(error) => Self::Sqlite(error),
        }
    }
}
