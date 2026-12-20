use std::path::Path;

use rusqlite::{
    Connection, OpenFlags, OptionalExtension, Transaction, TransactionBehavior, params,
};

use crate::database::{DatabaseOpenError, connect, open_database, validate_database};
use crate::{SessionId, SessionPayload, StorageError};

const APPLICATION_ID: i32 = i32::from_be_bytes(*b"ASES");
const SCHEMA: &str = include_str!("sessions.sql");

#[path = "session_catalog.rs"]
mod catalog;
#[path = "session_dialogue.rs"]
mod dialogue;
#[path = "external_actions.rs"]
mod external_actions;
#[path = "memory_outbox.rs"]
mod memory_outbox;
#[path = "session_teams.rs"]
mod teams;
pub use catalog::SessionEntry;
pub use dialogue::{DialogueCursor, DialoguePage, DialoguePageStart, DialogueProjection};
pub use external_actions::{ExternalActionRecord, PendingExternalAction};

/// Синхронное хранилище с одним SQLite-соединением.
///
/// Операции блокируют вызывающий поток. SQLite ждёт освобождения блокировки
/// до пяти секунд. Безусловные сохранения одного ID не сливаются: в базе
/// остаётся снимок последней успешно зафиксированной записи.
pub struct SessionStore {
    connection: Connection,
}

impl SessionStore {
    fn ensure_preferences(&self) -> Result<(), StorageError> {
        self.connection.execute_batch(
            "CREATE TABLE IF NOT EXISTS session_preferences (
                workspace TEXT PRIMARY KEY NOT NULL, model TEXT, mode TEXT
            ) STRICT;",
        )?;
        Ok(())
    }

    /// Workspace defaults are independent of conversation focus and deletion.
    pub fn session_preferences(
        &self,
        workspace: &str,
    ) -> Result<(Option<String>, Option<String>), StorageError> {
        self.ensure_preferences()?;
        Ok(self
            .connection
            .query_row(
                "SELECT model, mode FROM session_preferences WHERE workspace=?",
                [workspace],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?
            .unwrap_or_default())
    }

    /// Update only explicit choices, preserving other fields set by another client.
    pub fn remember_preferences(
        &self,
        workspace: &str,
        model: Option<&str>,
        mode: Option<&str>,
    ) -> Result<(), StorageError> {
        self.ensure_preferences()?;
        self.connection.execute(
            "INSERT INTO session_preferences(workspace,model,mode) VALUES (?,?,?)
             ON CONFLICT(workspace) DO UPDATE SET
                model=coalesce(excluded.model,model), mode=coalesce(excluded.mode,mode)",
            params![workspace, model, mode],
        )?;
        Ok(())
    }

    /// Look up the project catalog without modifying its database.
    pub fn catalog_existing(
        path: &Path,
        workspace: &str,
    ) -> Result<Vec<SessionEntry>, StorageError> {
        let mut connection = connect(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        let tx = connection.transaction()?;
        validate_database(&tx, APPLICATION_ID)?;
        catalog::read_catalog(&tx, workspace)
    }

    /// Открывает базу для чтения и записи, создаёт файл и схему при необходимости.
    /// Родительский каталог должен существовать. URI SQLite не используются.
    ///
    /// Пустая база без метаданных инициализируется. Для чужой базы и неизвестной
    /// версии схемы возвращается ошибка.
    pub fn open(path: impl AsRef<Path>) -> Result<Self, StorageError> {
        let mut connection = open_database(path.as_ref(), APPLICATION_ID, SCHEMA)?;
        if let Err(error) = self::external_actions::prune_diagnostics(&mut connection) {
            agentor_diagnostics::warn!(event = "diagnostic_prune_failed", %error);
        }
        Ok(Self { connection })
    }

    /// Читает снимок из существующей базы в режиме SQLite только для чтения.
    /// Не создаёт файл или схему. Возвращает `Ok(None)` для неизвестного ID;
    /// отсутствующая, чужая база или неизвестная версия схемы дают ошибку.
    pub fn load_existing(
        path: impl AsRef<Path>,
        id: &SessionId,
    ) -> Result<Option<SessionPayload>, StorageError> {
        let mut connection = connect(path.as_ref(), OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        let transaction = connection.transaction()?;
        validate_database(&transaction, APPLICATION_ID)?;
        let payload = load_snapshot(&transaction, id)?;
        transaction.commit()?;
        Ok(payload)
    }

    /// Передаёт снимки из существующей базы по одному в одной транзакции чтения.
    /// Порядок не задан. Отсутствующая или чужая база даёт ошибку без создания файла или схемы.
    /// Если в базе больше `limit` строк, возвращает [`StorageError::SessionScanLimitExceeded`]
    /// до первого вызова `visit` и без чтения BLOB. Ошибка строки или `visit` прерывает
    /// обход; ранее выполненные действия `visit` не откатываются. Лимит относится к числу
    /// строк, а не к размеру отдельных ID или снимков.
    pub fn visit_existing<E: From<StorageError>>(
        path: impl AsRef<Path>,
        limit: u32,
        visit: impl FnMut(SessionId, &SessionPayload) -> Result<(), E>,
    ) -> Result<(), E> {
        Self::visit_snapshots(path.as_ref(), limit, true, visit)
    }

    /// Visits saved conversations for user-facing enumeration, excluding the private
    /// journals opened through a managed worker's owner.
    pub fn visit_conversations<E: From<StorageError>>(
        path: impl AsRef<Path>,
        limit: u32,
        visit: impl FnMut(SessionId, &SessionPayload) -> Result<(), E>,
    ) -> Result<(), E> {
        Self::visit_snapshots(path.as_ref(), limit, false, visit)
    }

    fn visit_snapshots<E: From<StorageError>>(
        path: &Path,
        limit: u32,
        include_workers: bool,
        mut visit: impl FnMut(SessionId, &SessionPayload) -> Result<(), E>,
    ) -> Result<(), E> {
        let mut connection =
            connect(path, OpenFlags::SQLITE_OPEN_READ_ONLY).map_err(StorageError::from)?;
        let transaction = connection.transaction().map_err(StorageError::from)?;
        validate_database(&transaction, APPLICATION_ID).map_err(StorageError::from)?;
        let filter = if !include_workers {
            " WHERE NOT EXISTS (SELECT 1 FROM session_workers WHERE session_workers.id=sessions.id)"
        } else {
            ""
        };
        let count: i64 = transaction
            .query_row(
                &format!("SELECT count(*) FROM (SELECT id FROM sessions{filter} LIMIT ?1)"),
                [i64::from(limit) + 1],
                |row| row.get(0),
            )
            .map_err(StorageError::from)?;
        if count > i64::from(limit) {
            return Err(StorageError::SessionScanLimitExceeded { limit }.into());
        }
        {
            let mut statement = transaction
                .prepare(&format!(
                    "SELECT payload_version, payload, id FROM sessions{filter}"
                ))
                .map_err(StorageError::from)?;
            let mut rows = statement.query([]).map_err(StorageError::from)?;
            while let Some(row) = rows.next().map_err(StorageError::from)? {
                let id = SessionId::new(row.get::<_, String>(2).map_err(StorageError::from)?)?;
                visit(id, &read_payload(row).map_err(StorageError::from)?)?;
            }
        }
        transaction.commit().map_err(StorageError::from)?;
        Ok(())
    }

    /// Заменяет существующий снимок, если его версия и байты совпадают с `expected`.
    /// Возвращает `false` для отсутствующей или изменившейся строки. Базу и схему не создаёт.
    pub fn compare_and_swap_existing(
        path: impl AsRef<Path>,
        id: &SessionId,
        expected: &SessionPayload,
        replacement: &SessionPayload,
    ) -> Result<bool, StorageError> {
        Self::compare_and_swap_existing_with_capture(path, id, expected, replacement, None)
    }

    /// Same conditional write, optionally committing one memory outbox record alongside it.
    pub fn compare_and_swap_existing_with_capture(
        path: impl AsRef<Path>,
        id: &SessionId,
        expected: &SessionPayload,
        replacement: &SessionPayload,
        capture: Option<(&[u8], &str, &[u8])>,
    ) -> Result<bool, StorageError> {
        let mut connection = connect(path.as_ref(), OpenFlags::SQLITE_OPEN_READ_WRITE)?;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        validate_database(&transaction, APPLICATION_ID)?;
        let updated = replace_snapshot(&transaction, id, expected, replacement)?;
        if updated != 0
            && let Some(capture) = capture
        {
            memory_outbox::insert(&transaction, id, capture)?;
        }
        transaction.commit()?;
        Ok(updated != 0)
    }

    /// Атомарно сохраняет снимок, если строка для `id` соответствует `expected`.
    /// `None` требует отсутствия строки; `Some` требует точного совпадения версии и байтов.
    /// Возвращает `false` при несовпадении. Сравнение по значениям не обнаруживает
    /// промежуточных записей, если текущее состояние снова совпадает с ожидаемым.
    pub fn compare_and_swap(
        &self,
        id: &SessionId,
        expected: Option<&SessionPayload>,
        replacement: &SessionPayload,
    ) -> Result<bool, StorageError> {
        self.compare_and_swap_with_capture(id, expected, replacement, None)
    }

    /// Same conditional write, optionally committing one memory outbox record alongside it.
    pub fn compare_and_swap_with_capture(
        &self,
        id: &SessionId,
        expected: Option<&SessionPayload>,
        replacement: &SessionPayload,
        capture: Option<(&[u8], &str, &[u8])>,
    ) -> Result<bool, StorageError> {
        // The store does not expose its connection or keep transactions across calls.
        let transaction =
            Transaction::new_unchecked(&self.connection, TransactionBehavior::Immediate)?;
        let updated = match expected {
            Some(expected) => replace_snapshot(&transaction, id, expected, replacement)?,
            None => transaction.execute(
                "INSERT INTO sessions (id, payload_version, payload)
                 SELECT ?1, ?2, ?3 WHERE NOT EXISTS (
                     SELECT 1 FROM session_workers WHERE id=?1 AND deleted=1
                 )
                 ON CONFLICT (id) DO NOTHING",
                params![
                    id.as_str(),
                    replacement.version,
                    replacement.bytes.as_slice()
                ],
            )?,
        };
        if updated != 0
            && let Some(capture) = capture
        {
            memory_outbox::insert(&transaction, id, capture)?;
        }
        transaction.commit()?;
        Ok(updated != 0)
    }

    /// Атомарно создаёт или полностью заменяет снимок сессии.
    ///
    /// Версия формата и байты фиксируются одной транзакцией. Повторный вызов
    /// с тем же ID и снимком сохраняет те же данные. Сохранение не включает
    /// побочные эффекты операций вне базы.
    pub fn save(&mut self, id: &SessionId, payload: &SessionPayload) -> Result<(), StorageError> {
        let transaction = self.connection.transaction()?;
        transaction.execute(
            "INSERT INTO sessions (id, payload_version, payload) VALUES (?1, ?2, ?3)
             ON CONFLICT (id) DO UPDATE SET
                 payload_version = excluded.payload_version,
                 payload = excluded.payload",
            params![id.as_str(), payload.version, payload.bytes.as_slice()],
        )?;
        transaction.commit()?;
        Ok(())
    }

    /// Читает последний снимок целиком в память, возвращает `Ok(None)` для неизвестного ID.
    /// Проверка поддержки версии формата остаётся за вызывающим кодом.
    pub fn load(&self, id: &SessionId) -> Result<Option<SessionPayload>, StorageError> {
        Ok(load_snapshot(&self.connection, id)?)
    }
}

fn load_snapshot(
    connection: &Connection,
    id: &SessionId,
) -> rusqlite::Result<Option<SessionPayload>> {
    connection
        .query_row(
            "SELECT payload_version, payload FROM sessions WHERE id = ?1",
            [id.as_str()],
            read_payload,
        )
        .optional()
}

fn read_payload(row: &rusqlite::Row<'_>) -> rusqlite::Result<SessionPayload> {
    Ok(SessionPayload {
        version: row.get(0)?,
        bytes: row.get(1)?,
    })
}

fn replace_snapshot(
    transaction: &Transaction<'_>,
    id: &SessionId,
    expected: &SessionPayload,
    replacement: &SessionPayload,
) -> rusqlite::Result<usize> {
    transaction.execute(
        "UPDATE sessions SET payload_version = ?4, payload = ?5
         WHERE id = ?1 AND payload_version = ?2 AND payload = ?3",
        params![
            id.as_str(),
            expected.version,
            expected.bytes.as_slice(),
            replacement.version,
            replacement.bytes.as_slice(),
        ],
    )
}

impl From<DatabaseOpenError> for StorageError {
    fn from(error: DatabaseOpenError) -> Self {
        match error {
            DatabaseOpenError::InvalidPath => Self::InvalidPath,
            DatabaseOpenError::ForeignDatabase => Self::NotSessionDatabase,
            DatabaseOpenError::UnsupportedSchemaVersion { found } => {
                Self::UnsupportedSchemaVersion { found }
            }
            DatabaseOpenError::Sqlite(error) => Self::Sqlite(error),
        }
    }
}
