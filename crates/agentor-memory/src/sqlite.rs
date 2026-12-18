use std::num::NonZeroU32;
use std::path::Path;
use std::time::Duration;

use rusqlite::types::{FromSql, FromSqlError, FromSqlResult, ValueRef};
use rusqlite::{
    Connection, OpenFlags, OptionalExtension, Row, ToSql, TransactionBehavior, ffi, params,
    params_from_iter,
};

use crate::{
    MemoryDeleteOutcome, MemoryEntry, MemoryError, MemoryId, MemoryScope, MemorySource,
    MemoryUpdateOutcome, Provenance, recall::lowercase,
};

mod automatic;
mod capture;
mod consolidation;

pub use capture::{CaptureAdmission, CaptureBatch};
pub use consolidation::ConsolidationPreview;

const APPLICATION_ID: i32 = i32::from_be_bytes(*b"AGMM");
const LEGACY_SCHEMA_VERSION: i32 = 1;
const CAPTURE_SCHEMA_VERSION: i32 = 3;
const SCHEMA_VERSION: i32 = 4;

/// Синхронное хранилище с одним SQLite-соединением.
///
/// Операции блокируют вызывающий поток. При конкурирующих правках SQLite ждёт
/// освобождения блокировки до пяти секунд. Для проверки состояния перед правкой
/// или удалением используйте [`Self::update_if_unchanged`] или [`Self::delete_if_unchanged`].
pub struct MemoryStore {
    connection: Connection,
}

impl MemoryStore {
    /// Открывает или создаёт выделенную локальную базу. Родительский каталог
    /// должен существовать. Чужая база и неизвестная версия схемы отклоняются.
    pub fn open(path: impl AsRef<Path>) -> Result<Self, MemoryError> {
        let mut connection = connect(
            path.as_ref(),
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_CREATE,
            Duration::from_secs(5),
        )?;
        initialize_schema(&mut connection)?;
        Ok(Self { connection })
    }

    /// Открывает существующую базу только для чтения, без инициализации схемы.
    /// Не ждёт освобождения блокировки, чтобы необязательная подборка не задерживала ход.
    pub fn open_read_only(path: impl AsRef<Path>) -> Result<Self, MemoryError> {
        let connection = connect(
            path.as_ref(),
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW,
            Duration::ZERO,
        )?;
        match schema_identity(&connection)? {
            (APPLICATION_ID, LEGACY_SCHEMA_VERSION..=SCHEMA_VERSION) => Ok(Self { connection }),
            (APPLICATION_ID, found) => Err(MemoryError::UnsupportedSchemaVersion { found }),
            _ => Err(MemoryError::NotMemoryDatabase),
        }
    }

    /// Создаёт запись. Совпадение ID или точного текста в области даёт
    /// [`MemoryError::DuplicateEntry`] и оставляет существующие данные без изменений.
    pub fn insert(&self, entry: &MemoryEntry) -> Result<(), MemoryError> {
        let transaction = begin_write(&self.connection)?;
        insert_entry(&transaction, entry)?;
        automatic::protect_topic(&transaction, &entry.scope, &entry.id)?;
        transaction.commit()?;
        Ok(())
    }

    /// Inserts a model observation without allowing it to recreate an operator-deleted ID.
    /// Explicit operator inserts use `insert` and may deliberately reuse that ID.
    pub fn insert_observation(&self, entry: &MemoryEntry) -> Result<bool, MemoryError> {
        self.insert_with_evidence(entry, None)
    }

    /// Bind a file digest to the same revision as the code observation.
    pub fn insert_with_evidence(
        &self,
        entry: &MemoryEntry,
        digest: Option<&[u8; 32]>,
    ) -> Result<bool, MemoryError> {
        let tx = begin_write(&self.connection)?;
        if automatic::protected_topic(&tx, &entry.scope, &entry.id)?
            && get_entry(&tx, &entry.scope, &entry.id)?.is_none()
        {
            return Ok(false);
        }
        insert_entry(&tx, entry)?;
        automatic::protect_topic(&tx, &entry.scope, &entry.id)?;
        set_digest(&tx, &entry.scope, &entry.id, digest)?;
        tx.commit()?;
        Ok(true)
    }

    /// Возвращает запись по ID в указанной области, если она существует.
    pub fn get(
        &self,
        scope: &MemoryScope,
        id: &MemoryId,
    ) -> Result<Option<MemoryEntry>, MemoryError> {
        get_entry(&self.connection, scope, id)
    }

    /// Ищет буквальную подстроку через Unicode-приведение символов к нижнему
    /// регистру. Пустой запрос возвращает записи области без фильтра по тексту.
    /// Сначала возвращаются новые факты, при совпадении времени — по ID.
    pub fn search(
        &self,
        scope: &MemoryScope,
        query: &str,
        limit: NonZeroU32,
    ) -> Result<Vec<MemoryEntry>, MemoryError> {
        let (kind, namespace, subject) = scope_key(scope);
        let mut statement = self.connection.prepare(
            "SELECT id, text, source, source_reference, recorded_at_unix_ms
             FROM entries
             WHERE scope_kind = ?1 AND scope_namespace = ?2 AND scope_subject = ?3
               AND instr(search_text, ?4) > 0
             ORDER BY recorded_at_unix_ms DESC, id
             LIMIT ?5",
        )?;
        let rows = statement.query_map(
            params![kind, namespace, subject, lowercase(query), limit.get()],
            |row| read_entry(row, scope),
        )?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// Selects compact candidates for prompt context from exactly one scope.
    /// Ranks by distinct query term matches, then source and recency. A query
    /// without significant terms returns nothing; manual search is unaffected.
    pub fn recall(
        &self,
        scope: &MemoryScope,
        query: &str,
        limit: NonZeroU32,
    ) -> Result<Vec<MemoryEntry>, MemoryError> {
        let terms = crate::recall_terms(query);
        if terms.is_empty() {
            return Ok(Vec::new());
        }
        let (kind, namespace, subject) = scope_key(scope);
        let limit = limit.get();
        let base_params: [&dyn ToSql; 4] = [&kind, &namespace, &subject, &limit];
        let term_slots = (5..5 + terms.len())
            .map(|index| format!("(?{index})"))
            .collect::<Vec<_>>()
            .join(", ");
        let mut statement = self.connection.prepare(&format!(
            "WITH terms(term) AS (VALUES {term_slots}), candidates AS (
                 SELECT id, text, source, source_reference, recorded_at_unix_ms,
                        (SELECT count(*) FROM terms
                         WHERE instr(search_text, term) > 0 OR instr(lower(id), term) > 0) AS score
                 FROM entries
                 WHERE scope_kind = ?1 AND scope_namespace = ?2 AND scope_subject = ?3
                   AND length(CAST(text AS BLOB)) <= 4096
                   AND length(CAST(id AS BLOB)) <= 512
                   AND length(CAST(coalesce(source_reference, '') AS BLOB)) <= 512
             )
             SELECT id, text, source, source_reference, recorded_at_unix_ms FROM candidates
             WHERE score > 0
             ORDER BY score DESC, CASE source WHEN 'user' THEN 0 WHEN 'code' THEN 1 ELSE 2 END,
                      recorded_at_unix_ms DESC, id
             LIMIT ?4"
        ))?;
        let rows = statement.query_map(
            params_from_iter(
                base_params
                    .into_iter()
                    .chain(terms.iter().map(|term| term as &dyn ToSql)),
            ),
            |row| read_entry(row, scope),
        )?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// Атомарно заменяет текст и происхождение по паре области и ID.
    /// Возвращает `false`, если запись отсутствует. При конфликте текста
    /// возвращает [`MemoryError::DuplicateEntry`] и сохраняет старую запись.
    pub fn update(&self, entry: &MemoryEntry) -> Result<bool, MemoryError> {
        let transaction = begin_write(&self.connection)?;
        let updated = update_entry(
            &transaction,
            &entry.scope,
            &entry.id,
            &entry.text,
            &entry.provenance,
        )?;
        if updated {
            automatic::protect_topic(&transaction, &entry.scope, &entry.id)?;
        }
        transaction.commit()?;
        Ok(updated)
    }

    /// Атомарно заменяет текст и происхождение, если запись по области и ID
    /// из `expected` совпадает с ним по всем полям. `expected` — состояние,
    /// которое вызывающий код прочитал до правки. Сравнение по значениям
    /// не обнаруживает промежуточных изменений с возвратом к тем же значениям.
    ///
    /// Новый текст проверяется только при совпадении. Ошибки валидации,
    /// уникальности и SQLite не изменяют запись.
    pub fn update_if_unchanged(
        &mut self,
        expected: &MemoryEntry,
        text: &str,
        provenance: &Provenance,
    ) -> Result<MemoryUpdateOutcome, MemoryError> {
        self.update_with_evidence(expected, text, provenance, None)
    }

    /// As `update_if_unchanged`, also replacing any prior evidence atomically.
    pub fn update_with_evidence(
        &mut self,
        expected: &MemoryEntry,
        text: &str,
        provenance: &Provenance,
        digest: Option<&[u8; 32]>,
    ) -> Result<MemoryUpdateOutcome, MemoryError> {
        let transaction = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let outcome = match get_entry(&transaction, &expected.scope, &expected.id)? {
            None => MemoryUpdateOutcome::NotFound,
            Some(current) if current == *expected => {
                update_entry(
                    &transaction,
                    &expected.scope,
                    &expected.id,
                    text,
                    provenance,
                )?;
                automatic::protect_topic(&transaction, &expected.scope, &expected.id)?;
                set_digest(&transaction, &expected.scope, &expected.id, digest)?;
                MemoryUpdateOutcome::Updated
            }
            Some(_) => MemoryUpdateOutcome::Conflict,
        };
        transaction.commit()?;
        Ok(outcome)
    }

    /// Missing, legacy and concurrently replaced observations are unverified.
    pub fn source_digest(&self, entry: &MemoryEntry) -> Result<Option<[u8; 32]>, MemoryError> {
        if schema_identity(&self.connection)?.1 < CAPTURE_SCHEMA_VERSION {
            return Ok(None);
        }
        let (kind, namespace, subject) = scope_key(&entry.scope);
        Ok(self.connection.query_row(
            "SELECT source_digest FROM entries WHERE scope_kind=?1 AND scope_namespace=?2 AND scope_subject=?3
             AND id=?4 AND text=?5 AND source='code' AND source_reference IS ?6 AND recorded_at_unix_ms=?7",
            params![kind,namespace,subject,entry.id.as_str(),entry.text,entry.provenance.reference,entry.provenance.recorded_at_unix_ms],
            |row| row.get(0),
        ).optional()?.flatten())
    }

    /// Удаляет запись в указанной области. Повторное удаление возвращает `false`.
    pub fn delete(&self, scope: &MemoryScope, id: &MemoryId) -> Result<bool, MemoryError> {
        let transaction = begin_write(&self.connection)?;
        let deleted = delete_entry(&transaction, scope, id)?;
        transaction.commit()?;
        Ok(deleted)
    }

    /// Атомарно удаляет запись по области и ID из `expected`, только если она
    /// совпадает с ранее прочитанным `expected` по всем полям. Сравнение по
    /// значениям не обнаруживает промежуточных изменений с возвратом к тем же значениям.
    pub fn delete_if_unchanged(
        &mut self,
        expected: &MemoryEntry,
    ) -> Result<MemoryDeleteOutcome, MemoryError> {
        let transaction = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let outcome = match get_entry(&transaction, &expected.scope, &expected.id)? {
            None => MemoryDeleteOutcome::NotFound,
            Some(current) if current == *expected => {
                delete_entry(&transaction, &expected.scope, &expected.id)?;
                MemoryDeleteOutcome::Deleted
            }
            Some(_) => MemoryDeleteOutcome::Conflict,
        };
        transaction.commit()?;
        Ok(outcome)
    }
}

fn set_digest(
    tx: &Connection,
    scope: &MemoryScope,
    id: &MemoryId,
    digest: Option<&[u8; 32]>,
) -> rusqlite::Result<()> {
    if let Some(digest) = digest {
        let (kind, namespace, subject) = scope_key(scope);
        tx.execute("UPDATE entries SET source_digest=?5 WHERE scope_kind=?1 AND scope_namespace=?2 AND scope_subject=?3 AND id=?4 AND source='code'",
            params![kind,namespace,subject,id.as_str(),digest])?;
    }
    Ok(())
}

fn begin_write(connection: &Connection) -> rusqlite::Result<rusqlite::Transaction<'_>> {
    rusqlite::Transaction::new_unchecked(connection, TransactionBehavior::Immediate)
}

fn insert_entry(connection: &Connection, entry: &MemoryEntry) -> Result<(), MemoryError> {
    let (kind, namespace, subject) = scope_key(&entry.scope);
    let search_text = searchable_text(&entry.text)?;
    connection
        .execute(
            "INSERT INTO entries (
                 scope_kind, scope_namespace, scope_subject, id,
                 text, search_text, source, source_reference, recorded_at_unix_ms
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params![
                kind,
                namespace,
                subject,
                entry.id.as_str(),
                entry.text,
                search_text,
                entry.provenance.source.as_str(),
                entry.provenance.reference,
                entry.provenance.recorded_at_unix_ms,
            ],
        )
        .map_err(write_error)?;
    Ok(())
}

fn get_entry(
    connection: &Connection,
    scope: &MemoryScope,
    id: &MemoryId,
) -> Result<Option<MemoryEntry>, MemoryError> {
    let (kind, namespace, subject) = scope_key(scope);
    let entry = connection
        .query_row(
            "SELECT id, text, source, source_reference, recorded_at_unix_ms
             FROM entries
             WHERE scope_kind = ?1 AND scope_namespace = ?2 AND scope_subject = ?3 AND id = ?4",
            params![kind, namespace, subject, id.as_str()],
            |row| read_entry(row, scope),
        )
        .optional()?;
    Ok(entry)
}

fn update_entry(
    connection: &Connection,
    scope: &MemoryScope,
    id: &MemoryId,
    text: &str,
    provenance: &Provenance,
) -> Result<bool, MemoryError> {
    let (kind, namespace, subject) = scope_key(scope);
    let search_text = searchable_text(text)?;
    let changed = connection
        .execute(
            "UPDATE entries SET
                 text = ?5, search_text = ?6, source = ?7,
                 source_reference = ?8, recorded_at_unix_ms = ?9, source_digest = NULL
             WHERE scope_kind = ?1 AND scope_namespace = ?2 AND scope_subject = ?3 AND id = ?4",
            params![
                kind,
                namespace,
                subject,
                id.as_str(),
                text,
                search_text,
                provenance.source.as_str(),
                provenance.reference,
                provenance.recorded_at_unix_ms,
            ],
        )
        .map_err(write_error)?;
    Ok(changed != 0)
}

fn delete_entry(
    connection: &Connection,
    scope: &MemoryScope,
    id: &MemoryId,
) -> Result<bool, MemoryError> {
    let (kind, namespace, subject) = scope_key(scope);
    let changed = connection.execute(
        "DELETE FROM entries
         WHERE scope_kind = ?1 AND scope_namespace = ?2 AND scope_subject = ?3 AND id = ?4",
        params![kind, namespace, subject, id.as_str()],
    )?;
    if changed != 0 {
        automatic::protect_topic(connection, scope, id)?;
    }
    Ok(changed != 0)
}

fn connect(path: &Path, flags: OpenFlags, timeout: Duration) -> Result<Connection, MemoryError> {
    if path.as_os_str().is_empty() || path == Path::new(":memory:") {
        return Err(MemoryError::InvalidPath);
    }
    let connection = Connection::open_with_flags(path, flags)?;
    connection.busy_timeout(timeout)?;
    Ok(connection)
}

fn schema_identity(connection: &Connection) -> rusqlite::Result<(i32, i32)> {
    Ok((
        connection.pragma_query_value(None, "application_id", |row| row.get(0))?,
        connection.pragma_query_value(None, "user_version", |row| row.get(0))?,
    ))
}

fn initialize_schema(connection: &mut Connection) -> Result<(), MemoryError> {
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let identity = schema_identity(&transaction)?;
    match identity {
        (APPLICATION_ID, SCHEMA_VERSION) => return Ok(()),
        (APPLICATION_ID, CAPTURE_SCHEMA_VERSION) => {}
        (APPLICATION_ID, 2) => {}
        (APPLICATION_ID, LEGACY_SCHEMA_VERSION) => automatic::initialize(&transaction)?,
        (APPLICATION_ID, found) => return Err(MemoryError::UnsupportedSchemaVersion { found }),
        (0, 0) => {
            let has_objects: bool = transaction.query_row(
                "SELECT EXISTS (SELECT 1 FROM sqlite_schema)",
                [],
                |row| row.get(0),
            )?;
            if has_objects {
                return Err(MemoryError::NotMemoryDatabase);
            }
            transaction.execute_batch(
                "CREATE TABLE entries (
                     scope_kind TEXT NOT NULL,
                     scope_namespace TEXT NOT NULL,
                     scope_subject TEXT NOT NULL,
                     id TEXT NOT NULL,
                     text TEXT NOT NULL,
                     search_text TEXT NOT NULL,
                     source TEXT NOT NULL CHECK (source IN ('user', 'code', 'hypothesis')),
                     source_reference TEXT,
                     recorded_at_unix_ms INTEGER NOT NULL,
                     PRIMARY KEY (scope_kind, scope_namespace, scope_subject, id),
                     UNIQUE (scope_kind, scope_namespace, scope_subject, text)
                 ) STRICT;",
            )?;
            transaction.pragma_update(None, "application_id", APPLICATION_ID)?;
            automatic::initialize(&transaction)?;
        }
        _ => return Err(MemoryError::NotMemoryDatabase),
    }
    if identity != (APPLICATION_ID, CAPTURE_SCHEMA_VERSION) {
        capture::initialize(&transaction)?;
    }
    capture::initialize_permits(&transaction)?;
    transaction.pragma_update(None, "user_version", SCHEMA_VERSION)?;
    transaction.commit()?;
    Ok(())
}

fn scope_key(scope: &MemoryScope) -> (&'static str, &str, &str) {
    match scope {
        MemoryScope::User => ("user", "", ""),
        MemoryScope::Project(project) => ("project", "", project.as_str()),
        MemoryScope::Worktree { project, worktree } => {
            ("worktree", project.as_str(), worktree.as_str())
        }
        MemoryScope::Team(team) => ("team", "", team.as_str()),
        MemoryScope::Agent { project, agent } => ("agent", project.as_str(), agent.as_str()),
    }
}

fn read_entry(row: &Row<'_>, scope: &MemoryScope) -> rusqlite::Result<MemoryEntry> {
    Ok(MemoryEntry {
        scope: scope.clone(),
        id: row.get(0)?,
        text: row.get(1)?,
        provenance: Provenance {
            source: row.get(2)?,
            reference: row.get(3)?,
            recorded_at_unix_ms: row.get(4)?,
        },
    })
}

impl FromSql for MemoryId {
    fn column_result(value: ValueRef<'_>) -> FromSqlResult<Self> {
        Self::new(value.as_str()?).map_err(|error| FromSqlError::Other(Box::new(error)))
    }
}

impl FromSql for MemorySource {
    fn column_result(value: ValueRef<'_>) -> FromSqlResult<Self> {
        match value.as_str()? {
            "user" => Ok(Self::User),
            "code" => Ok(Self::Code),
            "hypothesis" => Ok(Self::Hypothesis),
            _ => Err(FromSqlError::InvalidType),
        }
    }
}

fn searchable_text(text: &str) -> Result<String, MemoryError> {
    if text.trim().is_empty() || text.contains('\0') {
        return Err(MemoryError::InvalidText);
    }
    Ok(lowercase(text))
}

fn write_error(error: rusqlite::Error) -> MemoryError {
    match &error {
        rusqlite::Error::SqliteFailure(details, _)
            if matches!(
                details.extended_code.get(),
                ffi::SQLITE_CONSTRAINT_PRIMARYKEY | ffi::SQLITE_CONSTRAINT_UNIQUE
            ) =>
        {
            MemoryError::DuplicateEntry
        }
        _ => error.into(),
    }
}
