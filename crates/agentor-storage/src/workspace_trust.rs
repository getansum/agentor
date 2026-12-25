use std::path::Path;

use agentor_workspace::WorkspaceRoot;
use rusqlite::{OpenFlags, OptionalExtension, TransactionBehavior, params};
use thiserror::Error;

use crate::database::{
    DatabaseOpenError, Schema, connect, connect_read_only_if_present, initialize_database,
    validate_database,
};

const SCHEMA: Schema = Schema {
    application_id: i32::from_be_bytes(*b"AGWT"),
    version: 1,
    sql: "CREATE TABLE workspace_trust (
    root BLOB PRIMARY KEY,
    decision INTEGER NOT NULL CHECK (decision IN (0, 1))
) STRICT, WITHOUT ROWID;",
};

/// Явное решение пользователя о доверии рабочему каталогу.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkspaceTrustDecision {
    Trusted,
    Untrusted,
}

/// Хранилище решений о доверии с точным сравнением канонического пути.
///
/// Вызывающий код выбирает выделенный локальный файл базы. Дочерние каталоги
/// не наследуют решение. Запись не удостоверяет содержимое каталога или его
/// неизменность по сохранённому пути.
pub struct WorkspaceTrustStore;

impl WorkspaceTrustStore {
    /// Читает явное решение в режиме SQLite только для чтения.
    /// Отсутствие файла или записи даёт `Ok(None)` и не предоставляет доверия.
    /// Чужая база и неизвестная версия схемы отклоняются.
    pub fn lookup(
        path: impl AsRef<Path>,
        root: &WorkspaceRoot,
    ) -> Result<Option<WorkspaceTrustDecision>, WorkspaceTrustError> {
        let Some(mut connection) = connect_read_only_if_present(path.as_ref())? else {
            return Ok(None);
        };
        let transaction = connection.transaction()?;
        validate_database(&transaction, SCHEMA)?;
        let value = transaction
            .query_row(
                "SELECT decision FROM workspace_trust WHERE root = ?1",
                [root_key(root)],
                |row| row.get(0),
            )
            .optional()?;
        transaction.commit()?;
        match value {
            None => Ok(None),
            Some(0) => Ok(Some(WorkspaceTrustDecision::Untrusted)),
            Some(1) => Ok(Some(WorkspaceTrustDecision::Trusted)),
            Some(found) => Err(WorkspaceTrustError::InvalidDecision { found }),
        }
    }

    /// Атомарно сохраняет или заменяет решение для точного канонического пути.
    /// Файл и схема создаются при необходимости; родительский каталог должен
    /// существовать. Чужая база и неизвестная версия схемы отклоняются.
    pub fn record(
        path: impl AsRef<Path>,
        root: &WorkspaceRoot,
        decision: WorkspaceTrustDecision,
    ) -> Result<(), WorkspaceTrustError> {
        Self::write(path.as_ref(), root, decision, true).map(|_| ())
    }

    /// Grant trust only if no refusal exists, including one recorded during confirmation.
    /// Returns false if the workspace was explicitly marked untrusted.
    pub fn grant(
        path: impl AsRef<Path>,
        root: &WorkspaceRoot,
    ) -> Result<bool, WorkspaceTrustError> {
        Self::write(path.as_ref(), root, WorkspaceTrustDecision::Trusted, false)
    }

    fn write(
        path: &Path,
        root: &WorkspaceRoot,
        decision: WorkspaceTrustDecision,
        replace: bool,
    ) -> Result<bool, WorkspaceTrustError> {
        let mut connection = connect(
            path,
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_CREATE,
        )?;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        initialize_database(&transaction, SCHEMA)?;
        let value = match decision {
            WorkspaceTrustDecision::Untrusted => 0,
            WorkspaceTrustDecision::Trusted => 1,
        };
        let changed = transaction.execute(
            "INSERT INTO workspace_trust (root, decision) VALUES (?1, ?2)
             ON CONFLICT (root) DO UPDATE SET decision = excluded.decision
             WHERE ?3 OR workspace_trust.decision = 1",
            params![root_key(root), value, replace],
        )?;
        transaction.commit()?;
        Ok(changed == 1)
    }
}

// Use stable OS-specific encodings instead of Rust's implementation-defined OsStr encoding.
// Distinct prefixes prevent a key collision if a database is moved between these platforms.
#[cfg(unix)]
fn root_key(root: &WorkspaceRoot) -> Vec<u8> {
    use std::os::unix::ffi::OsStrExt;

    let mut key = vec![b'U'];
    key.extend_from_slice(root.as_path().as_os_str().as_bytes());
    key
}

#[cfg(windows)]
fn root_key(root: &WorkspaceRoot) -> Vec<u8> {
    use std::os::windows::ffi::OsStrExt;

    let mut key = vec![b'W'];
    key.extend(
        root.as_path()
            .as_os_str()
            .encode_wide()
            .flat_map(u16::to_le_bytes),
    );
    key
}

/// Ошибка локального хранилища доверия к рабочим каталогам.
#[derive(Debug, Error)]
pub enum WorkspaceTrustError {
    #[error("workspace trust requires a persistent database path")]
    InvalidPath,
    #[error("database does not belong to Agentor workspace trust")]
    NotWorkspaceTrustDatabase,
    #[error("unsupported workspace trust database schema version: {found}")]
    UnsupportedSchemaVersion { found: i32 },
    #[error("invalid stored workspace trust decision: {found}")]
    InvalidDecision { found: i64 },
    #[error("workspace trust database error: {0}")]
    Sqlite(#[from] rusqlite::Error),
}

impl From<DatabaseOpenError> for WorkspaceTrustError {
    fn from(error: DatabaseOpenError) -> Self {
        match error {
            DatabaseOpenError::InvalidPath => Self::InvalidPath,
            DatabaseOpenError::ForeignDatabase => Self::NotWorkspaceTrustDatabase,
            DatabaseOpenError::UnsupportedSchemaVersion { found } => {
                Self::UnsupportedSchemaVersion { found }
            }
            DatabaseOpenError::Sqlite(error) => Self::Sqlite(error),
        }
    }
}
