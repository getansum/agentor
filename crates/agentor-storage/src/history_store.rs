use std::path::Path;

use rusqlite::{Connection, OptionalExtension, Row, Rows, Transaction, params};

use crate::database::{
    DatabaseOpenError, Schema, connect_read_only_if_present, open_database, validate_database,
};
use crate::history::{
    ChangeSetId, ChangeSetOrigin, FileChange, FileHistoryError, FileRevision, FileVersionId,
    HistoryCoverage, HistoryPath, HistoryWorkspaceId, RecentFileHistory, RecordedFileChange,
};

const SCHEMA: Schema = Schema {
    application_id: i32::from_be_bytes(*b"AHIS"),
    version: 1,
    sql: "CREATE TABLE change_sets (
    id INTEGER PRIMARY KEY,
    operation_id TEXT NOT NULL UNIQUE,
    workspace TEXT NOT NULL
) STRICT;
CREATE TABLE file_changes (
    id INTEGER PRIMARY KEY,
    change_set INTEGER NOT NULL REFERENCES change_sets(id),
    before_path TEXT,
    before_version TEXT,
    after_path TEXT,
    after_version TEXT,
    CHECK ((before_path IS NULL) = (before_version IS NULL)),
    CHECK ((after_path IS NULL) = (after_version IS NULL)),
    CHECK (before_path IS NOT NULL OR after_path IS NOT NULL)
) STRICT;
CREATE INDEX file_changes_before_path ON file_changes(before_path);
CREATE INDEX file_changes_after_path ON file_changes(after_path);
CREATE INDEX file_changes_change_set ON file_changes(change_set);
CREATE TABLE change_set_origins (
    change_set INTEGER PRIMARY KEY REFERENCES change_sets(id),
    source INTEGER NOT NULL REFERENCES change_sets(id),
    kind TEXT NOT NULL CHECK (kind IN ('undo', 'redo')),
    CHECK (change_set <> source)
) STRICT;
CREATE INDEX change_set_origins_source ON change_set_origins(source);",
};

const SELECT_CHANGE_SET: &str =
    "SELECT sets.operation_id, before_path, before_version, after_path, after_version
     FROM file_changes AS changes
     JOIN change_sets AS sets ON sets.id = changes.change_set
     WHERE sets.workspace = ?1 AND sets.operation_id = ?2
     ORDER BY changes.id";

const SELECT_CHANGE_SET_FOR_PATH: &str =
    "SELECT sets.operation_id, before_path, before_version, after_path, after_version
     FROM file_changes AS changes
     JOIN change_sets AS sets ON sets.id = changes.change_set
     WHERE sets.workspace = ?1 AND sets.operation_id = ?2
       AND (before_path = ?3 OR after_path = ?3)
     ORDER BY changes.id";

// SQLite can merge the two path indexes in rowid order. Exclude a match on both
// sides from the second branch; IS NOT also admits rows with a NULL before_path.
const SELECT_RECENT_HISTORY: &str =
    "SELECT sets.operation_id, before_path, before_version, after_path, after_version,
            changes.id AS change_id
     FROM file_changes AS changes
     JOIN change_sets AS sets ON sets.id = changes.change_set
     WHERE sets.workspace = ?1 AND before_path = ?2
     UNION ALL
     SELECT sets.operation_id, before_path, before_version, after_path, after_version,
            changes.id AS change_id
     FROM file_changes AS changes
     JOIN change_sets AS sets ON sets.id = changes.change_set
     WHERE sets.workspace = ?1 AND after_path = ?2 AND before_path IS NOT ?2
     ORDER BY change_id DESC
      LIMIT ?3";

const SELECT_VERSION_MEMBERSHIP: &str = "SELECT
    EXISTS (
        SELECT 1 FROM file_changes AS changes
        JOIN change_sets AS sets ON sets.id = changes.change_set
        WHERE sets.workspace = ?1
          AND ((before_path = ?2 AND before_version = ?3)
            OR (after_path = ?2 AND after_version = ?3))
    ),
    EXISTS (
        SELECT 1 FROM file_changes AS changes
        JOIN change_sets AS sets ON sets.id = changes.change_set
        WHERE sets.workspace = ?1
          AND ((before_path = ?2 AND before_version = ?4)
            OR (after_path = ?2 AND after_version = ?4))
    )";

/// Синхронный журнал подтверждённых файловых изменений с одним SQLite-соединением.
///
/// SQLite ждёт освобождения блокировки до пяти секунд. Вызывающий код
/// подтверждает изменение, владеет снимками и отвечает за связь записи с
/// действием в рабочем дереве. Транзакция журнала охватывает только базу.
pub struct FileHistoryStore {
    connection: Connection,
}

impl FileHistoryStore {
    /// Открывает выделенный файл базы, создавая его и схему при необходимости.
    /// Родительский каталог должен существовать. Временные базы и URI не используются.
    /// Базы истории версий 1 и 2 обновляются атомарно. Чужая база и неизвестная версия отклоняются.
    pub fn open(path: impl AsRef<Path>) -> Result<Self, FileHistoryError> {
        let connection = open_database(path.as_ref(), SCHEMA)?;
        Ok(Self { connection })
    }

    /// Атомарно добавляет непустой пакет подтверждённых изменений одного рабочего дерева.
    ///
    /// ID уникален во всей базе. Даже повтор идентичного пакета возвращает
    /// [`FileHistoryError::DuplicateChangeSet`] и сохраняет исходную запись.
    /// При ошибке записи пакет не появляется в журнале частично.
    pub fn record(
        &mut self,
        id: &ChangeSetId,
        workspace: &HistoryWorkspaceId,
        changes: &[FileChange],
    ) -> Result<(), FileHistoryError> {
        self.record_with_origin(id, workspace, changes, &ChangeSetOrigin::Original)
    }

    /// Атомарно добавляет пакет подтверждённых изменений и его происхождение.
    ///
    /// Для Undo и Redo целевой пакет должен быть уже записан в этом рабочем
    /// дереве. Redo дополнительно требует, чтобы цель была Undo. Отсутствующая
    /// или чужая цель даёт [`FileHistoryError::ChangeSetSourceNotFound`].
    /// Как в [`Self::record`], непустой пакет с занятым ID отклоняется;
    /// один источник можно использовать для нескольких пакетов с разными ID.
    pub fn record_with_origin(
        &mut self,
        id: &ChangeSetId,
        workspace: &HistoryWorkspaceId,
        changes: &[FileChange],
        origin: &ChangeSetOrigin,
    ) -> Result<(), FileHistoryError> {
        if changes.is_empty() {
            return Err(FileHistoryError::EmptyChangeSet);
        }

        let transaction = self.connection.transaction()?;
        let inserted = transaction.execute(
            "INSERT INTO change_sets (operation_id, workspace) VALUES (?1, ?2)
             ON CONFLICT (operation_id) DO NOTHING",
            params![id.as_str(), workspace.as_str()],
        )?;
        if inserted == 0 {
            return Err(FileHistoryError::DuplicateChangeSet);
        }
        let change_set = transaction.last_insert_rowid();
        insert_origin(&transaction, change_set, workspace, origin)?;

        {
            let mut insert = transaction.prepare(
                "INSERT INTO file_changes
                 (change_set, before_path, before_version, after_path, after_version)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
            )?;
            for change in changes {
                let before = change.before();
                let after = change.after();
                insert.execute(params![
                    change_set,
                    before.map(|revision| revision.path.as_str()),
                    before.map(|revision| revision.version.as_str()),
                    after.map(|revision| revision.path.as_str()),
                    after.map(|revision| revision.version.as_str()),
                ])?;
            }
        }
        transaction.commit()?;
        Ok(())
    }

    /// Возвращает происхождение пакета по точному ID в выбранном рабочем дереве.
    /// `None` означает отсутствующий или чужой пакет.
    pub fn change_set_origin(
        &self,
        workspace: &HistoryWorkspaceId,
        id: &ChangeSetId,
    ) -> Result<Option<ChangeSetOrigin>, FileHistoryError> {
        let row = self
            .connection
            .query_row(
                "SELECT origin.kind, source.operation_id
             FROM change_sets AS recorded
             LEFT JOIN change_set_origins AS origin ON origin.change_set = recorded.id
             LEFT JOIN change_sets AS source
                ON source.id = origin.source AND source.workspace = recorded.workspace
             WHERE recorded.workspace = ?1 AND recorded.operation_id = ?2",
                params![workspace.as_str(), id.as_str()],
                |row| {
                    Ok((
                        row.get::<_, Option<String>>(0)?,
                        row.get::<_, Option<String>>(1)?,
                    ))
                },
            )
            .optional()?;

        let origin = match row {
            None => return Ok(None),
            Some((None, None)) => ChangeSetOrigin::Original,
            Some((Some(kind), Some(source))) => match kind.as_str() {
                "undo" => ChangeSetOrigin::Undo {
                    source: ChangeSetId::new(source)?,
                },
                "redo" => ChangeSetOrigin::Redo {
                    undo: ChangeSetId::new(source)?,
                },
                _ => return Err(FileHistoryError::InvalidStoredOrigin),
            },
            _ => return Err(FileHistoryError::InvalidStoredOrigin),
        };
        Ok(Some(origin))
    }

    /// Возвращает историю пути в выбранном рабочем дереве целиком в память.
    ///
    /// Строки идут от старых пакетов к новым по порядку фиксации транзакций;
    /// внутри пакета сохраняется порядок входного среза. Изменение совпадает
    /// по пути до или после операции и возвращается один раз. История по
    /// цепочке переименований автоматически не объединяется.
    pub fn history(
        &self,
        workspace: &HistoryWorkspaceId,
        path: &HistoryPath,
    ) -> Result<Vec<RecordedFileChange>, FileHistoryError> {
        let mut statement = self.connection.prepare(
            "SELECT sets.operation_id, before_path, before_version, after_path, after_version
             FROM file_changes AS changes
             JOIN change_sets AS sets ON sets.id = changes.change_set
             WHERE sets.workspace = ?1 AND (before_path = ?2 OR after_path = ?2)
             ORDER BY changes.id",
        )?;
        let rows = statement.query(params![workspace.as_str(), path.as_str()])?;
        read_changes(rows, workspace)
    }

    /// Возвращает до `limit` последних записей пути в порядке [`Self::history`].
    ///
    /// Пути и рабочие деревья сравниваются буквально. Совпадение с любой
    /// стороной изменения учитывается один раз. Лимит применяется к записям,
    /// поэтому выборка может начинаться с середины пакета. При нулевом лимите
    /// список пуст, а `coverage` показывает, есть ли совпадения. Строка за
    /// границей выборки проверяется на наличие без декодирования содержимого.
    pub fn recent_history(
        &self,
        workspace: &HistoryWorkspaceId,
        path: &HistoryPath,
        limit: u32,
    ) -> Result<RecentFileHistory, FileHistoryError> {
        let mut statement = self.connection.prepare(SELECT_RECENT_HISTORY)?;
        let mut rows = statement.query(params![
            workspace.as_str(),
            path.as_str(),
            i64::from(limit) + 1,
        ])?;
        let mut entries = Vec::new();
        for _ in 0..limit {
            let Some(row) = rows.next()? else {
                break;
            };
            entries.push(read_change(row, workspace)?);
        }
        let coverage = if rows.next()?.is_some() {
            HistoryCoverage::HasOlder
        } else {
            HistoryCoverage::Complete
        };
        entries.reverse();
        Ok(RecentFileHistory { entries, coverage })
    }

    /// Проверяет наличие двух версий пути в выбранном рабочем дереве.
    ///
    /// Флаги возвращаются в порядке аргументов из одного снимка SQLite.
    /// Путь и версия сравниваются буквально и должны совпасть на одной
    /// стороне изменения. Одинаковые ID дают два одинаковых флага.
    /// Проверка читает только журнал; наличие содержимого версии не проверяется.
    pub fn contains_versions(
        &self,
        workspace: &HistoryWorkspaceId,
        path: &HistoryPath,
        first: &FileVersionId,
        second: &FileVersionId,
    ) -> Result<(bool, bool), FileHistoryError> {
        Ok(self.connection.query_row(
            SELECT_VERSION_MEMBERSHIP,
            params![
                workspace.as_str(),
                path.as_str(),
                first.as_str(),
                second.as_str()
            ],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?)
    }

    /// Reads a committed batch without creating or migrating the history database.
    pub fn read_existing_change_set(
        path: &Path,
        workspace: &HistoryWorkspaceId,
        id: &ChangeSetId,
    ) -> Result<Vec<RecordedFileChange>, FileHistoryError> {
        let Some(mut connection) = connect_read_only_if_present(path)? else {
            return Ok(Vec::new());
        };
        let transaction = connection.transaction()?;
        validate_database(&transaction, SCHEMA)?;
        let changes = {
            let mut statement = transaction.prepare(SELECT_CHANGE_SET)?;
            let rows = statement.query(params![workspace.as_str(), id.as_str()])?;
            read_changes(rows, workspace)?
        };
        transaction.commit()?;
        Ok(changes)
    }

    /// Возвращает записи одного пакета в порядке, в котором они были переданы на запись.
    ///
    /// Оба ключа сравниваются буквально. Пустой результат означает, что в
    /// выбранном рабочем дереве нет записей этого пакета, в том числе когда ID
    /// принадлежит другому дереву. Ошибки SQLite и декодирования возвращаются
    /// без частичного результата.
    pub fn change_set(
        &self,
        workspace: &HistoryWorkspaceId,
        id: &ChangeSetId,
    ) -> Result<Vec<RecordedFileChange>, FileHistoryError> {
        let mut statement = self.connection.prepare(SELECT_CHANGE_SET)?;
        let rows = statement.query(params![workspace.as_str(), id.as_str()])?;
        read_changes(rows, workspace)
    }

    /// Возвращает записи выбранного пакета для точного пути в порядке записи.
    ///
    /// Путь до или после операции совпадает буквально. Запись возвращается
    /// целиком, включая обе стороны переименования, и только один раз.
    /// Пустой результат означает, что совпадений нет, в том числе когда пакет
    /// отсутствует или принадлежит другому рабочему дереву. Как в
    /// [`Self::change_set`], ключи сравниваются буквально, а ошибки SQLite и
    /// декодирования выбранных записей возвращаются без частичного результата.
    pub fn change_set_for_path(
        &self,
        workspace: &HistoryWorkspaceId,
        id: &ChangeSetId,
        path: &HistoryPath,
    ) -> Result<Vec<RecordedFileChange>, FileHistoryError> {
        let mut statement = self.connection.prepare(SELECT_CHANGE_SET_FOR_PATH)?;
        let rows = statement.query(params![workspace.as_str(), id.as_str(), path.as_str()])?;
        read_changes(rows, workspace)
    }
}

fn insert_origin(
    transaction: &Transaction<'_>,
    change_set: i64,
    workspace: &HistoryWorkspaceId,
    origin: &ChangeSetOrigin,
) -> Result<(), FileHistoryError> {
    let (kind, source) = match origin {
        ChangeSetOrigin::Original => return Ok(()),
        ChangeSetOrigin::Undo { source } => ("undo", source),
        ChangeSetOrigin::Redo { undo } => ("redo", undo),
    };
    let target = transaction
        .query_row(
            "SELECT source.id, origin.kind IS 'undo'
         FROM change_sets AS source
         LEFT JOIN change_set_origins AS origin ON origin.change_set = source.id
         WHERE source.workspace = ?1 AND source.operation_id = ?2 AND source.id <> ?3",
            params![workspace.as_str(), source.as_str(), change_set],
            |row| Ok((row.get::<_, i64>(0)?, row.get::<_, bool>(1)?)),
        )
        .optional()?;
    let Some((target, is_undo)) = target else {
        return Err(FileHistoryError::ChangeSetSourceNotFound {
            source_id: source.clone(),
        });
    };
    if matches!(origin, ChangeSetOrigin::Redo { .. }) && !is_undo {
        return Err(FileHistoryError::RedoSourceNotUndo {
            source_id: source.clone(),
        });
    }
    transaction.execute(
        "INSERT INTO change_set_origins (change_set, source, kind) VALUES (?1, ?2, ?3)",
        params![change_set, target, kind],
    )?;
    Ok(())
}

fn read_changes(
    mut rows: Rows<'_>,
    workspace: &HistoryWorkspaceId,
) -> Result<Vec<RecordedFileChange>, FileHistoryError> {
    let mut changes = Vec::new();
    while let Some(row) = rows.next()? {
        changes.push(read_change(row, workspace)?);
    }
    Ok(changes)
}

fn read_change(
    row: &Row<'_>,
    workspace: &HistoryWorkspaceId,
) -> Result<RecordedFileChange, FileHistoryError> {
    let before = read_revision(row, 1, 2)?;
    let after = read_revision(row, 3, 4)?;
    let change = match (before, after) {
        (None, Some(after)) => FileChange::Created { after },
        (Some(before), Some(after)) => FileChange::Modified { before, after },
        (Some(before), None) => FileChange::Deleted { before },
        (None, None) => return Err(FileHistoryError::InvalidStoredChange),
    };
    Ok(RecordedFileChange {
        change_set_id: ChangeSetId::new(row.get::<_, String>(0)?)?,
        workspace: workspace.clone(),
        change,
    })
}

fn read_revision(
    row: &Row<'_>,
    path_column: usize,
    version_column: usize,
) -> Result<Option<FileRevision>, FileHistoryError> {
    match (
        row.get::<_, Option<String>>(path_column)?,
        row.get::<_, Option<String>>(version_column)?,
    ) {
        (Some(path), Some(version)) => Ok(Some(FileRevision {
            path: HistoryPath::new(path)?,
            version: FileVersionId::new(version)?,
        })),
        (None, None) => Ok(None),
        _ => Err(FileHistoryError::InvalidStoredChange),
    }
}

impl From<DatabaseOpenError> for FileHistoryError {
    fn from(error: DatabaseOpenError) -> Self {
        match error {
            DatabaseOpenError::InvalidPath => Self::InvalidPath,
            DatabaseOpenError::ForeignDatabase => Self::NotHistoryDatabase,
            DatabaseOpenError::UnsupportedSchemaVersion { found } => {
                Self::UnsupportedSchemaVersion { found }
            }
            DatabaseOpenError::Sqlite(error) => Self::Sqlite(error),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        FileHistoryStore, SELECT_CHANGE_SET, SELECT_CHANGE_SET_FOR_PATH, SELECT_RECENT_HISTORY,
        SELECT_VERSION_MEMBERSHIP, params,
    };

    #[test]
    fn change_set_uses_index_without_sorting() -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let store = FileHistoryStore::open(directory.path().join("history.sqlite3"))?;
        let mut statement = store
            .connection
            .prepare(&format!("EXPLAIN QUERY PLAN {SELECT_CHANGE_SET}"))?;
        let plan: Vec<String> = statement
            .query_map(["workspace", "operation"], |row| row.get(3))?
            .collect::<rusqlite::Result<_>>()?;
        assert!(
            plan.iter().any(|step| step
                .starts_with("SEARCH changes USING INDEX file_changes_change_set (change_set=?)")),
            "{plan:?}"
        );
        assert!(
            !plan.iter().any(|step| step.contains("TEMP B-TREE")),
            "{plan:?}"
        );
        Ok(())
    }

    #[test]
    fn change_set_for_path_searches_one_package_without_sorting()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let store = FileHistoryStore::open(directory.path().join("history.sqlite3"))?;
        let mut statement = store
            .connection
            .prepare(&format!("EXPLAIN QUERY PLAN {SELECT_CHANGE_SET_FOR_PATH}"))?;
        let plan: Vec<String> = statement
            .query_map(["workspace", "operation", "path"], |row| row.get(3))?
            .collect::<rusqlite::Result<_>>()?;
        assert_eq!(plan.len(), 2, "{plan:?}");
        assert!(
            plan[0].starts_with("SEARCH sets USING INDEX ")
                && plan[0].ends_with(" (operation_id=?)"),
            "{plan:?}"
        );
        assert_eq!(
            plan[1], "SEARCH changes USING INDEX file_changes_change_set (change_set=?)",
            "{plan:?}"
        );
        Ok(())
    }

    #[test]
    fn recent_history_merges_path_indexes_without_sorting() -> Result<(), Box<dyn std::error::Error>>
    {
        let directory = tempfile::tempdir()?;
        let store = FileHistoryStore::open(directory.path().join("history.sqlite3"))?;
        let mut statement = store
            .connection
            .prepare(&format!("EXPLAIN QUERY PLAN {SELECT_RECENT_HISTORY}"))?;
        let plan: Vec<String> = statement
            .query_map(params!["workspace", "path", 2], |row| row.get(3))?
            .collect::<rusqlite::Result<_>>()?;
        for index in ["file_changes_before_path", "file_changes_after_path"] {
            assert!(
                plan.iter()
                    .any(|step| step.starts_with(&format!("SEARCH changes USING INDEX {index} "))),
                "{plan:?}"
            );
        }
        assert!(
            !plan.iter().any(|step| step.contains("TEMP B-TREE")),
            "{plan:?}"
        );
        Ok(())
    }

    #[test]
    fn version_membership_uses_both_path_indexes() -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let store = FileHistoryStore::open(directory.path().join("history.sqlite3"))?;
        let mut statement = store
            .connection
            .prepare(&format!("EXPLAIN QUERY PLAN {SELECT_VERSION_MEMBERSHIP}"))?;
        let plan: Vec<String> = statement
            .query_map(["workspace", "path", "first", "second"], |row| row.get(3))?
            .collect::<rusqlite::Result<_>>()?;
        for index in ["file_changes_before_path", "file_changes_after_path"] {
            assert_eq!(
                plan.iter()
                    .filter(|step| step.starts_with(&format!("SEARCH changes USING INDEX {index} ")))
                    .count(),
                2,
                "{plan:?}"
            );
        }
        Ok(())
    }
}
