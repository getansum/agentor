//! Хранилище Agentor Environment: одна SQLite-база на среду с записями
//! проектов, рабочих корней и диалогов, каталог неизменяемых объектов и
//! межпроцессное владение диалогами.
//!
//! Формат и раскладка — [этап 1 плана Agentor OS] (`docs/environment-storage.md`):
//! чистый старт без миграций прежних баз. Прежние базы `.agentor/local` не
//! открываются и не перезаписываются.
//!
//! Клиенты не получают SQL, соединение или произвольный доступ к объектам:
//! схема, ограничения и транзакции находятся внутри этого модуля. Создание
//! среды — явная операция [`EnvironmentRoot::initialize`]; открытие
//! [`EnvironmentRoot::open`] не подменяет отсутствующую базу пустой и
//! отклоняет чужую базу и неизвестную версию схемы.
//!
//! [этап 1 плана Agentor OS]: docs/environment-storage.md

use std::{fs, io, path::Path, path::PathBuf};

use rusqlite::{Connection, ErrorCode, OpenFlags, TransactionBehavior};

use crate::database::{self, DatabaseOpenError};
mod catalog;
mod error;
mod ids;
mod lock;
mod objects;
mod records;
mod sessions;
mod settings;

pub use catalog::{ConversationFilter, ConversationRecord, ProjectRecord, WorkspaceBinding};
pub use error::EnvironmentError;
pub use ids::{
    AttemptId, CommitId, ConversationId, ConversationScope, GitContext, GitRef, ObjectId,
    ProjectId, RecordKind, StateKind, WorkspaceId,
};
pub use lock::ConversationLock;
pub use records::{
    NewSessionEntry, NewSessionRecord, NewSessionState, Seq, SessionRecord, SessionStateEntry,
    SessionTimeline,
};

pub use sessions::{NewSession, SessionEntry, SessionPreferences, SessionScope, TitleSource};
pub use settings::{SettingChange, SettingInitiator, SettingNotice, SettingWrite, StoredSetting};

/// Схема среды: записи каталога среды. Область диалога и привязка корня
/// проверяются на уровне схемы; инварианты — из таблицы
/// «Ответственность и связи» `docs/environment-storage.md`.
const SCHEMA: database::Schema = database::Schema {
    application_id: i32::from_be_bytes(*b"AENV"),
    version: 2,
    sql: "CREATE TABLE projects (
    id TEXT PRIMARY KEY,
    name TEXT NOT NULL,
    created_at_ms INTEGER NOT NULL
) STRICT, WITHOUT ROWID;

CREATE TABLE workspaces (
    id TEXT PRIMARY KEY,
    project_id TEXT NOT NULL REFERENCES projects(id),
    canonical_path BLOB NOT NULL,
    binding_revision INTEGER NOT NULL,
    created_at_ms INTEGER NOT NULL,
    last_number INTEGER NOT NULL DEFAULT 0
) STRICT, WITHOUT ROWID;

CREATE UNIQUE INDEX workspaces_canonical_path ON workspaces(canonical_path);

CREATE TABLE conversations (
    created_seq INTEGER PRIMARY KEY AUTOINCREMENT,
    id TEXT NOT NULL UNIQUE,
    kind TEXT NOT NULL CHECK (kind IN ('system', 'workspace')),
    workspace_id TEXT REFERENCES workspaces(id),
    git_kind TEXT CHECK (git_kind IN ('none', 'branch', 'detached')),
    git_target TEXT,
    title TEXT,
    activity_at_ms INTEGER NOT NULL,
    revision INTEGER NOT NULL DEFAULT 0,
    head_seq INTEGER NOT NULL DEFAULT 0,
    session TEXT,
    number INTEGER,
    title_pinned INTEGER NOT NULL DEFAULT 0,
    selected_at INTEGER,
    hidden INTEGER NOT NULL DEFAULT 0,
    CHECK (
        (kind = 'system' AND workspace_id IS NULL AND git_kind IS NULL AND git_target IS NULL)
        OR (kind = 'workspace' AND workspace_id IS NOT NULL
            AND ((git_kind = 'none' AND git_target IS NULL)
                OR (git_kind IN ('branch', 'detached') AND git_target IS NOT NULL)))
    )
) STRICT;

CREATE INDEX conversations_activity ON conversations(activity_at_ms DESC, created_seq DESC);
CREATE INDEX conversations_workspace ON conversations(workspace_id);
CREATE UNIQUE INDEX conversations_session ON conversations(workspace_id, session)
    WHERE session IS NOT NULL AND hidden = 0;
CREATE UNIQUE INDEX conversations_number ON conversations(workspace_id, number)
    WHERE number IS NOT NULL;

CREATE TABLE session_focus (
    workspace_id TEXT NOT NULL REFERENCES workspaces(id),
    git TEXT NOT NULL,
    selected TEXT REFERENCES conversations(id),
    model TEXT,
    mode TEXT,
    PRIMARY KEY (workspace_id, git)
) STRICT, WITHOUT ROWID;

CREATE TABLE session_records (
    conversation_id TEXT NOT NULL REFERENCES conversations(id),
    seq INTEGER NOT NULL,
    at_ms INTEGER NOT NULL,
    kind TEXT NOT NULL,
    attempt_id TEXT,
    parent_attempt_id TEXT,
    payload TEXT NOT NULL,
    PRIMARY KEY (conversation_id, seq)
) STRICT, WITHOUT ROWID;

CREATE INDEX session_records_attempt
    ON session_records(conversation_id, attempt_id)
    WHERE attempt_id IS NOT NULL;

CREATE TABLE session_state (
    conversation_id TEXT NOT NULL REFERENCES conversations(id),
    kind TEXT NOT NULL,
    seq INTEGER NOT NULL,
    payload TEXT NOT NULL,
    PRIMARY KEY (conversation_id, kind)
) STRICT, WITHOUT ROWID;",
};

/// Переменная окружения с явным расположением среды пользователя.
pub const ENVIRONMENT_OVERRIDE: &str = "AGENTOR_ENVIRONMENT";

/// Корневой каталог среды: `environment.sqlite3`, `objects/`, `locks/`, `tmp/`.
///
/// По умолчанию среда живёт в приватном каталоге пользователя вне checkout
/// ([`EnvironmentRoot::user_default`]); явный путь задаётся
/// [`EnvironmentRoot::at`]. Путь не берётся из конфигурации проекта.
#[derive(Clone, Debug)]
pub struct EnvironmentRoot(PathBuf);

impl EnvironmentRoot {
    /// Каталог среды по умолчанию: приватные данные пользователя ОС.
    /// Не создаёт каталоги; недоступная база при открытии — ошибка,
    /// а не повод создать вторую среду.
    ///
    /// Абсолютный путь в переменной [`ENVIRONMENT_OVERRIDE`] заменяет его:
    /// так среду переносят на другой диск и изолируют в тестах.
    pub fn user_default() -> Result<Self, EnvironmentError> {
        if let Some(path) = std::env::var_os(ENVIRONMENT_OVERRIDE)
            .map(PathBuf::from)
            .filter(|path| path.is_absolute())
        {
            return Ok(Self::at(path));
        }
        Ok(Self::at(
            user_data_base()?.join("agentor").join("environment"),
        ))
    }

    /// Явное расположение среды; используется тестами и переопределением
    /// пути клиентом.
    pub fn at(path: impl Into<PathBuf>) -> Self {
        Self(path.into())
    }

    /// Корневой каталог среды.
    pub fn as_path(&self) -> &Path {
        &self.0
    }

    /// Путь опубликованного объекта: `<objects>/<первые два символа>/<остаток>`.
    /// Публичен, чтобы тесты могли повредить файл и проверить обнаружение
    /// повреждения; бизнес-код читает объекты через `read_object`.
    pub fn object_path(&self, id: &ObjectId) -> PathBuf {
        let (prefix, rest) = id.relative_path();
        self.objects_path().join(prefix).join(rest)
    }

    /// Явно создаёт пустую среду и открывает её: каталоги раскладки и базу
    /// со схемой. Существующая база не перезаписывается.
    pub fn initialize(&self) -> Result<EnvironmentStore, EnvironmentError> {
        let database = self.database_path();
        if database.symlink_metadata().is_ok() {
            return Err(EnvironmentError::AlreadyInitialized { path: database });
        }
        // The user's data directory may not hold an `agentor` directory yet:
        // the first launch creates the path down to the environment. Only the
        // environment itself is private to the owner.
        if let Some(parent) = self.as_path().parent() {
            fs::create_dir_all(parent)?;
        }
        ensure_directory(self.as_path())?;
        ensure_directory(&self.objects_path())?;
        ensure_directory(&self.locks_path())?;
        ensure_directory(&self.tmp_path())?;
        let connection = database::open_database(&database, SCHEMA)?;
        connection.execute_batch(settings::TABLES)?;
        agentor_diagnostics::debug!(event = "environment_initialized", path = %database.display());
        Ok(EnvironmentStore {
            connection,
            root: Some(self.clone()),
        })
    }

    /// Открывает существующую среду без создания чего-либо: отсутствие базы,
    /// чужая база и неизвестная версия схемы дают ошибку.
    pub fn open(&self) -> Result<EnvironmentStore, EnvironmentError> {
        let database = self.database_path();
        // A missing database is the primary condition: opening must not
        // substitute it with a fresh environment.
        require_database_file(&database)?;
        require_directory(self.as_path())?;
        require_directory(&self.objects_path())?;
        require_directory(&self.locks_path())?;
        require_directory(&self.tmp_path())?;
        // Without SQLITE_OPEN_CREATE: a database deleted after the check above
        // must not silently become a fresh environment.
        let mut connection = match database::connect(&database, OpenFlags::SQLITE_OPEN_READ_WRITE) {
            Ok(connection) => connection,
            Err(DatabaseOpenError::Sqlite(error))
                if error.sqlite_error_code() == Some(ErrorCode::CannotOpen) =>
            {
                return Err(EnvironmentError::MissingDatabase { path: database });
            }
            Err(error) => return Err(error.into()),
        };
        connection.pragma_update(None, "foreign_keys", true)?;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        database::initialize_database(&transaction, SCHEMA)?;
        transaction.execute_batch(settings::TABLES)?;
        transaction.commit()?;
        agentor_diagnostics::debug!(event = "environment_opened", path = %database.display());
        Ok(EnvironmentStore {
            connection,
            root: Some(self.clone()),
        })
    }

    pub(crate) fn database_path(&self) -> PathBuf {
        self.0.join("environment.sqlite3")
    }

    /// Хранилище неизменяемых объектов (крупные вложения и содержимое версий).
    /// Раскладка резервируется на этапе 1; запись объектов — следующий шаг.
    pub(crate) fn objects_path(&self) -> PathBuf {
        self.0.join("objects")
    }

    pub(crate) fn locks_path(&self) -> PathBuf {
        self.0.join("locks")
    }

    pub(crate) fn tmp_path(&self) -> PathBuf {
        self.0.join("tmp")
    }
}

/// Владелец соединения со средой. Операции каталога — в [`EnvironmentStore`];
/// вызываются из runtime, а не напрямую клиентами.
pub struct EnvironmentStore {
    connection: Connection,
    /// `None` for an environment in memory.
    root: Option<EnvironmentRoot>,
}

impl EnvironmentStore {
    /// Среда в памяти процесса: те же записи и состояния, но на диске не
    /// остаётся ничего. Объектов и других клиентов у неё нет.
    pub fn in_memory() -> Result<Self, EnvironmentError> {
        let mut connection = Connection::open_in_memory()?;
        connection.pragma_update(None, "foreign_keys", true)?;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        database::initialize_database(&transaction, SCHEMA)?;
        transaction.execute_batch(settings::TABLES)?;
        transaction.commit()?;
        Ok(Self {
            connection,
            root: None,
        })
    }

    /// Каталог среды, из которого открыто хранилище; `None` — среда в памяти.
    pub fn root(&self) -> Option<&EnvironmentRoot> {
        self.root.as_ref()
    }

    /// Начинает исключительную транзакцию; приватно для модуля environment.
    pub(crate) fn immediate(&mut self) -> Result<rusqlite::Transaction<'_>, EnvironmentError> {
        Ok(self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?)
    }
}

fn user_data_base() -> Result<PathBuf, EnvironmentError> {
    #[cfg(windows)]
    {
        std::env::var_os("LOCALAPPDATA")
            .map(PathBuf::from)
            .filter(|path| path.is_absolute())
            .ok_or(EnvironmentError::NoUserDirectory)
    }
    #[cfg(target_os = "macos")]
    {
        std::env::home_dir()
            .map(|home| home.join("Library").join("Application Support"))
            .ok_or(EnvironmentError::NoUserDirectory)
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        if let Some(data_home) = std::env::var_os("XDG_DATA_HOME")
            .map(PathBuf::from)
            .filter(|path| path.is_absolute())
        {
            return Ok(data_home);
        }
        std::env::home_dir()
            .map(|home| home.join(".local").join("share"))
            .ok_or(EnvironmentError::NoUserDirectory)
    }
}

/// Создаёт каталог с правами только для владельца и проверяет, что это
/// настоящий каталог в каноническом расположении, не ссылка.
fn ensure_directory(path: &Path) -> Result<(), EnvironmentError> {
    let builder = &mut fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    if let Err(error) = builder.create(path)
        && error.kind() != io::ErrorKind::AlreadyExists
    {
        return Err(error.into());
    }
    require_directory(path)
}

fn require_directory(path: &Path) -> Result<(), EnvironmentError> {
    // The final component must be a real directory: `symlink_metadata` rejects
    // a symlink in its place. Intermediate links stay acceptable.
    let real = fs::symlink_metadata(path).is_ok_and(|meta| meta.is_dir());
    if real {
        Ok(())
    } else {
        Err(EnvironmentError::IncompleteLayout {
            path: path.to_path_buf(),
        })
    }
}

fn require_database_file(path: &Path) -> Result<(), EnvironmentError> {
    match fs::symlink_metadata(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            Err(EnvironmentError::MissingDatabase {
                path: path.to_path_buf(),
            })
        }
        Err(error) => Err(error.into()),
        // The final component must be a regular file, not a symlink or directory.
        Ok(meta) if meta.is_file() => Ok(()),
        Ok(_) => Err(EnvironmentError::IncompleteLayout {
            path: path.to_path_buf(),
        }),
    }
}
