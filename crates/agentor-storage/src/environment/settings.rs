//! Настройки проекта: значение, история изменений и журнал уведомлений
//! (`docs/settings-contract.md`).
//!
//! Хранилище не знает реестра настроек и не проверяет смысл значения: ключ и
//! значение выбирает runtime. Здесь гарантируется, что значение, квитанция и
//! уведомление записаны одной транзакцией, что ревизия ключа только растёт —
//! в том числе при сбросе — и что повтор операции не создаёт второй записи.

use rusqlite::{Connection, OptionalExtension, Row, params};

use super::{EnvironmentStore, error::EnvironmentError, ids::ProjectId};

/// Таблицы появились после первых созданных сред, поэтому создаются и вместе
/// со схемой, и при открытии базы без них.
pub(super) const TABLES: &str = "CREATE TABLE IF NOT EXISTS settings (
    scope_kind TEXT NOT NULL CHECK (scope_kind = 'project'),
    scope_id TEXT NOT NULL REFERENCES projects(id),
    key TEXT NOT NULL,
    value TEXT,
    revision INTEGER NOT NULL,
    PRIMARY KEY (scope_kind, scope_id, key)
) STRICT, WITHOUT ROWID;

CREATE TABLE IF NOT EXISTS setting_changes (
    scope_kind TEXT NOT NULL,
    scope_id TEXT NOT NULL,
    key TEXT NOT NULL,
    revision INTEGER NOT NULL,
    operation_id TEXT NOT NULL UNIQUE,
    before TEXT,
    after TEXT,
    at_ms INTEGER NOT NULL,
    initiator TEXT NOT NULL CHECK (initiator IN ('operator', 'model')),
    confirmed_by TEXT NOT NULL,
    activation TEXT NOT NULL,
    reverts TEXT,
    PRIMARY KEY (scope_kind, scope_id, key, revision),
    FOREIGN KEY (scope_kind, scope_id, key) REFERENCES settings(scope_kind, scope_id, key)
) STRICT, WITHOUT ROWID;

CREATE TABLE IF NOT EXISTS environment_changes (
    cursor INTEGER PRIMARY KEY AUTOINCREMENT,
    scope_kind TEXT NOT NULL,
    scope_id TEXT NOT NULL,
    key TEXT NOT NULL,
    revision INTEGER NOT NULL
) STRICT;";

/// Значение ключа в проекте. Отсутствие значения и значение, равное
/// унаследованному, различны; ревизия `0` — ключ ни разу не меняли.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct StoredSetting {
    pub value: Option<String>,
    pub revision: u64,
}

/// Кто предложил изменение. Подтверждает его всегда оператор в клиенте.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SettingInitiator {
    Operator,
    Model,
}

impl SettingInitiator {
    fn as_str(self) -> &'static str {
        match self {
            Self::Operator => "operator",
            Self::Model => "model",
        }
    }
}

/// Подтверждённая запись одного ключа.
#[derive(Clone, Copy, Debug)]
pub struct SettingWrite<'a> {
    /// ID операции: повтор с тем же ID возвращает первую квитанцию.
    pub operation: &'a str,
    /// `None` удаляет собственное значение проекта.
    pub value: Option<&'a str>,
    /// Ревизия, относительно которой оператор видел изменение.
    pub expected_revision: u64,
    pub initiator: SettingInitiator,
    /// Клиент, в котором дано подтверждение.
    pub confirmed_by: &'a str,
    /// Момент, с которого значение действует.
    pub activation: &'a str,
    pub at_ms: i64,
    /// Операция, которую эта запись отменяет.
    pub reverts: Option<&'a str>,
}

/// Запись истории и квитанция изменения.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SettingChange {
    pub operation: String,
    pub before: Option<String>,
    pub after: Option<String>,
    pub revision: u64,
    pub at_ms: i64,
    pub initiator: SettingInitiator,
    pub confirmed_by: String,
    pub activation: String,
    pub reverts: Option<String>,
}

/// Уведомление журнала: что изменилось, без значения. Получатель перечитывает
/// настройку сам, поэтому потеря уведомления не теряет запись.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SettingNotice {
    pub cursor: i64,
    pub project: ProjectId,
    pub key: String,
    pub revision: u64,
}

impl EnvironmentStore {
    pub fn project_setting(
        &self,
        project: &ProjectId,
        key: &str,
    ) -> Result<StoredSetting, EnvironmentError> {
        stored(&self.connection, project, key)
    }

    /// Записывает значение, квитанцию и уведомление одной транзакцией. Устаревшая
    /// ревизия отклоняется с [`EnvironmentError::SettingConflict`], ID чужой
    /// операции — с [`EnvironmentError::OperationConflict`]; при ошибке не
    /// меняется ничего.
    pub fn change_project_setting(
        &mut self,
        project: &ProjectId,
        key: &str,
        write: SettingWrite<'_>,
    ) -> Result<SettingChange, EnvironmentError> {
        let transaction = self.immediate()?;
        let known: bool = transaction.query_row(
            "SELECT EXISTS (SELECT 1 FROM projects WHERE id = ?1)",
            [project.as_str()],
            |row| row.get(0),
        )?;
        if !known {
            return Err(EnvironmentError::UnknownProject {
                id: project.clone(),
            });
        }
        let owner = transaction
            .query_row(
                "SELECT scope_id, key FROM setting_changes WHERE operation_id = ?1",
                [write.operation],
                |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
            )
            .optional()?;
        if let Some((scope, owned)) = owner {
            let receipt = change(&transaction, project, key, write.operation)?.filter(|receipt| {
                scope == project.as_str()
                    && owned == key
                    && receipt.after.as_deref() == write.value
                    && receipt.reverts.as_deref() == write.reverts
            });
            return receipt.ok_or_else(|| EnvironmentError::OperationConflict {
                operation: write.operation.to_owned(),
            });
        }
        let current = stored(&transaction, project, key)?;
        if current.revision != write.expected_revision {
            return Err(EnvironmentError::SettingConflict {
                expected: write.expected_revision,
                found: current.revision,
            });
        }
        let revision = to_sql(current.revision + 1)?;
        transaction.execute(
            "INSERT INTO settings (scope_kind, scope_id, key, value, revision)
             VALUES ('project', ?1, ?2, ?3, ?4)
             ON CONFLICT(scope_kind, scope_id, key) DO UPDATE SET
                value = excluded.value, revision = excluded.revision",
            params![project.as_str(), key, write.value, revision],
        )?;
        transaction.execute(
            "INSERT INTO setting_changes
                (scope_kind, scope_id, key, revision, operation_id, before, after, at_ms,
                 initiator, confirmed_by, activation, reverts)
             VALUES ('project', ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
            params![
                project.as_str(),
                key,
                revision,
                write.operation,
                current.value,
                write.value,
                write.at_ms,
                write.initiator.as_str(),
                write.confirmed_by,
                write.activation,
                write.reverts
            ],
        )?;
        transaction.execute(
            "INSERT INTO environment_changes (scope_kind, scope_id, key, revision)
             VALUES ('project', ?1, ?2, ?3)",
            params![project.as_str(), key, revision],
        )?;
        transaction.commit()?;
        Ok(SettingChange {
            operation: write.operation.to_owned(),
            before: current.value,
            after: write.value.map(str::to_owned),
            revision: current.revision + 1,
            at_ms: write.at_ms,
            initiator: write.initiator,
            confirmed_by: write.confirmed_by.to_owned(),
            activation: write.activation.to_owned(),
            reverts: write.reverts.map(str::to_owned),
        })
    }

    /// Квитанция операции `operation` над этим ключом, если она выполнена.
    pub fn project_setting_change(
        &self,
        project: &ProjectId,
        key: &str,
        operation: &str,
    ) -> Result<Option<SettingChange>, EnvironmentError> {
        change(&self.connection, project, key, operation)
    }

    /// Изменения ключа от последнего к первому: не более `limit` записей с
    /// ревизией меньше `before`, а без неё — с конца.
    pub fn project_setting_changes(
        &self,
        project: &ProjectId,
        key: &str,
        before: Option<u64>,
        limit: usize,
    ) -> Result<Vec<SettingChange>, EnvironmentError> {
        let mut statement = self.connection.prepare(&format!(
            "{CHANGE} WHERE scope_kind = 'project' AND scope_id = ?1 AND key = ?2
                AND (?3 IS NULL OR revision < ?3)
             ORDER BY revision DESC LIMIT ?4"
        ))?;
        let rows = statement.query_map(
            params![
                project.as_str(),
                key,
                before.map(to_sql).transpose()?,
                i64::try_from(limit).unwrap_or(i64::MAX)
            ],
            change_row,
        )?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// Уведомления после `cursor` по порядку записи, не более `limit`.
    pub fn setting_notices_since(
        &self,
        cursor: i64,
        limit: usize,
    ) -> Result<Vec<SettingNotice>, EnvironmentError> {
        let mut statement = self.connection.prepare(
            "SELECT cursor, scope_id, key, revision FROM environment_changes
             WHERE cursor > ?1 ORDER BY cursor LIMIT ?2",
        )?;
        let mut rows =
            statement.query(params![cursor, i64::try_from(limit).unwrap_or(i64::MAX)])?;
        let mut notices = Vec::new();
        while let Some(row) = rows.next()? {
            notices.push(SettingNotice {
                cursor: row.get(0)?,
                project: ProjectId::new(row.get::<_, String>(1)?)?,
                key: row.get(2)?,
                revision: revision(row, 3)?,
            });
        }
        Ok(notices)
    }
}

const CHANGE: &str = "SELECT operation_id, before, after, revision, at_ms, initiator,
        confirmed_by, activation, reverts
     FROM setting_changes";

fn stored(
    connection: &Connection,
    project: &ProjectId,
    key: &str,
) -> Result<StoredSetting, EnvironmentError> {
    Ok(connection
        .query_row(
            "SELECT value, revision FROM settings
             WHERE scope_kind = 'project' AND scope_id = ?1 AND key = ?2",
            params![project.as_str(), key],
            |row| {
                Ok(StoredSetting {
                    value: row.get(0)?,
                    revision: revision(row, 1)?,
                })
            },
        )
        .optional()?
        .unwrap_or_default())
}

fn change(
    connection: &Connection,
    project: &ProjectId,
    key: &str,
    operation: &str,
) -> Result<Option<SettingChange>, EnvironmentError> {
    Ok(connection
        .query_row(
            &format!(
                "{CHANGE} WHERE scope_kind = 'project' AND scope_id = ?1 AND key = ?2
                    AND operation_id = ?3"
            ),
            params![project.as_str(), key, operation],
            change_row,
        )
        .optional()?)
}

fn change_row(row: &Row<'_>) -> rusqlite::Result<SettingChange> {
    Ok(SettingChange {
        operation: row.get(0)?,
        before: row.get(1)?,
        after: row.get(2)?,
        revision: revision(row, 3)?,
        at_ms: row.get(4)?,
        // The table accepts only the two names.
        initiator: if row.get::<_, String>(5)? == SettingInitiator::Model.as_str() {
            SettingInitiator::Model
        } else {
            SettingInitiator::Operator
        },
        confirmed_by: row.get(6)?,
        activation: row.get(7)?,
        reverts: row.get(8)?,
    })
}

fn revision(row: &Row<'_>, index: usize) -> rusqlite::Result<u64> {
    let value: i64 = row.get(index)?;
    u64::try_from(value).map_err(|_| rusqlite::Error::IntegralValueOutOfRange(index, value))
}

fn to_sql(revision: u64) -> Result<i64, EnvironmentError> {
    i64::try_from(revision)
        .map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)).into())
}
