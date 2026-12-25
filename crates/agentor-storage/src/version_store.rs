use std::{
    io::{self, Read, Seek},
    path::Path,
};

use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use thiserror::Error;

use crate::database::{DatabaseOpenError, Schema, open_database};
use crate::history::FileVersionId;

const SCHEMA: Schema = Schema {
    application_id: i32::from_be_bytes(*b"AVER"),
    version: 1,
    sql: "CREATE TABLE file_versions (
    id TEXT PRIMARY KEY,
    size INTEGER NOT NULL
) STRICT, WITHOUT ROWID;
CREATE TABLE version_chunks (
    id TEXT NOT NULL REFERENCES file_versions(id),
    position INTEGER NOT NULL,
    bytes BLOB NOT NULL,
    PRIMARY KEY(id, position)
) STRICT, WITHOUT ROWID;",
};
const CHUNK_BYTES: usize = 64 * 1024;

/// Page bytes and the next byte offset, if more data remains.
pub type VersionPage = (Vec<u8>, Option<usize>);

/// Синхронное хранилище байтов версий с одним SQLite-соединением.
///
/// SQLite ждёт освобождения блокировки до пяти секунд. Одна база дедуплицирует
/// версии независимо от пути и рабочего дерева. Вызывающий код связывает ID
/// с журналом; общей транзакции с журналом или рабочим деревом нет.
/// Потоковая запись хранит версию порциями, чтение целиком ограничено памятью.
pub struct FileVersionStore {
    connection: Connection,
}

impl FileVersionStore {
    /// Открывает выделенный файл базы, создавая его и схему при необходимости.
    /// Родительский каталог должен существовать. Временные базы и URI не используются.
    /// Чужая база и неизвестная версия схемы отклоняются.
    pub fn open(path: impl AsRef<Path>) -> Result<Self, FileVersionError> {
        let connection = open_database(path.as_ref(), SCHEMA)?;
        Ok(Self { connection })
    }

    /// Атомарно сохраняет байты, включая пустые, и возвращает их BLAKE3 ID:
    /// 64 строчные шестнадцатеричные цифры.
    ///
    /// Повторная запись тех же байтов возвращает тот же ID без замены строки.
    /// Если под этим ID уже хранятся другие байты, возвращает
    /// [`FileVersionError::ContentMismatch`] и сохраняет исходную запись.
    pub fn put(&mut self, bytes: &[u8]) -> Result<FileVersionId, FileVersionError> {
        self.put_stream(&mut io::Cursor::new(bytes))
    }

    /// Saves an exact version using bounded chunks. Reads from the start of the
    /// source and checks its digest again before committing new chunks.
    pub fn put_stream(
        &mut self,
        source: &mut (impl Read + Seek),
    ) -> Result<FileVersionId, FileVersionError> {
        source.rewind()?;
        let mut hash = blake3::Hasher::new();
        let size = io::copy(source, &mut hash)?;
        let version = FileVersionId::from_blake3(hash.finalize());
        let size = i64::try_from(size).map_err(io::Error::other)?;
        source.rewind()?;

        let transaction = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let inserted = transaction.execute(
            "INSERT INTO file_versions (id, size) VALUES (?1, ?2) ON CONFLICT(id) DO NOTHING",
            params![version.as_str(), size],
        )? != 0;
        if !inserted {
            let stored_size: i64 = transaction.query_row(
                "SELECT size FROM file_versions WHERE id = ?1",
                [version.as_str()],
                |row| row.get(0),
            )?;
            if stored_size != size {
                return Err(FileVersionError::ContentMismatch { version });
            }
        }
        let mut hash = blake3::Hasher::new();
        let mut bytes = vec![0; CHUNK_BYTES];
        let mut remaining = size;
        let mut position = 0i64;
        while remaining > 0 {
            let len = remaining.min(CHUNK_BYTES as i64) as usize;
            let bytes = &mut bytes[..len];
            source.read_exact(bytes)?;
            hash.update(bytes);
            if inserted {
                transaction.execute(
                    "INSERT INTO version_chunks (id, position, bytes) VALUES (?1, ?2, ?3)",
                    params![version.as_str(), position, &*bytes],
                )?;
            } else {
                let matches = transaction
                    .query_row(
                        "SELECT bytes = ?3 FROM version_chunks WHERE id = ?1 AND position = ?2",
                        params![version.as_str(), position, &*bytes],
                        |row| row.get::<_, bool>(0),
                    )
                    .optional()?;
                if matches != Some(true) {
                    return Err(FileVersionError::ContentMismatch { version });
                }
            }
            remaining -= len as i64;
            position += 1;
        }
        if source.read(&mut [0])? != 0 || hash.finalize().to_hex().as_str() != version.as_str() {
            return Err(FileVersionError::ContentMismatch { version });
        }
        transaction.commit()?;
        Ok(version)
    }

    /// Возвращает байты версии целиком, проверив их BLAKE3 ID.
    ///
    /// Отсутствующая версия даёт `Ok(None)`.
    pub fn load(&self, version: &FileVersionId) -> Result<Option<Vec<u8>>, FileVersionError> {
        self.load_limited(version, usize::MAX)
    }

    /// Возвращает байты версии, если их размер не превышает `max_bytes`.
    ///
    /// Отсутствующая версия даёт `Ok(None)`, пустая версия умещается даже при
    /// нулевом лимите. Превышение даёт [`FileVersionError::TooLarge`] до чтения
    /// содержимого; для прочитанных байтов проверяется BLAKE3, как в [`Self::load`].
    pub fn load_limited(
        &self,
        version: &FileVersionId,
        max_bytes: usize,
    ) -> Result<Option<Vec<u8>>, FileVersionError> {
        let Some(size_bytes) = self.streamed_size(version)? else {
            return Ok(None);
        };
        if size_bytes > max_bytes {
            return Err(FileVersionError::TooLarge {
                version: version.clone(),
                size_bytes,
                max_bytes,
            });
        }
        let mut bytes = Vec::new();
        self.copy_chunks(version, size_bytes, &mut bytes)?;
        Ok(Some(bytes))
    }

    /// Stream a version to a sink, checking its digest and chunk layout. The
    /// sink must not publish these bytes unless this call returns success.
    pub fn copy_verified(
        &self,
        version: &FileVersionId,
        sink: &mut impl io::Write,
    ) -> Result<Option<usize>, FileVersionError> {
        let Some(size) = self.streamed_size(version)? else {
            return Ok(None);
        };
        self.copy_chunks(version, size, sink)?;
        Ok(Some(size))
    }

    /// Read only one byte page while verifying the entire version. Offsets are
    /// byte offsets, so a page may split a UTF-8 code point.
    pub fn load_page(
        &self,
        version: &FileVersionId,
        offset: usize,
        limit: usize,
    ) -> Result<Option<VersionPage>, FileVersionError> {
        let Some(size) = self.streamed_size(version)? else {
            return Ok(None);
        };
        let end = offset.saturating_add(limit).min(size);
        let mut position = 0usize;
        let mut bytes = Vec::new();
        self.visit_chunks(version, size, |chunk| {
            let start = offset.saturating_sub(position);
            let finish = end.saturating_sub(position).min(chunk.len());
            if start < finish {
                bytes.extend_from_slice(&chunk[start..finish]);
            }
            position += chunk.len();
            Ok(())
        })?;
        Ok(Some((bytes, (end < size && end > offset).then_some(end))))
    }

    fn streamed_size(&self, version: &FileVersionId) -> Result<Option<usize>, FileVersionError> {
        Ok(self
            .connection
            .query_row(
                "SELECT size FROM file_versions WHERE id = ?1",
                [version.as_str()],
                |row| {
                    let size: i64 = row.get(0)?;
                    usize::try_from(size)
                        .map_err(|_| rusqlite::Error::IntegralValueOutOfRange(0, size))
                },
            )
            .optional()?)
    }

    fn copy_chunks(
        &self,
        version: &FileVersionId,
        size: usize,
        sink: &mut impl io::Write,
    ) -> Result<(), FileVersionError> {
        self.visit_chunks(version, size, |chunk| sink.write_all(chunk))
    }

    fn visit_chunks(
        &self,
        version: &FileVersionId,
        size: usize,
        mut visit: impl FnMut(&[u8]) -> io::Result<()>,
    ) -> Result<(), FileVersionError> {
        let mut statement = self.connection.prepare(
            "SELECT position, bytes FROM version_chunks WHERE id = ?1 ORDER BY position",
        )?;
        let mut rows = statement.query([version.as_str()])?;
        let mut count = 0usize;
        let mut hash = blake3::Hasher::new();
        while let Some(row) = rows.next()? {
            let position: i64 = row.get(0)?;
            let chunk = row.get_ref(1)?.as_blob().map_err(rusqlite::Error::from)?;
            if usize::try_from(position).ok() != Some(count / CHUNK_BYTES)
                || chunk.len() != CHUNK_BYTES.min(size.saturating_sub(count))
                || chunk.is_empty()
            {
                return Err(FileVersionError::ContentMismatch {
                    version: version.clone(),
                });
            }
            count += chunk.len();
            hash.update(chunk);
            visit(chunk)?;
        }
        if count != size || hash.finalize().to_hex().as_str() != version.as_str() {
            return Err(FileVersionError::ContentMismatch {
                version: version.clone(),
            });
        }
        Ok(())
    }
}

/// Ошибка локального хранилища байтов версий.
#[derive(Debug, Error)]
pub enum FileVersionError {
    #[error("file versions require a persistent database path")]
    InvalidPath,
    #[error("database does not belong to Agentor file versions")]
    NotVersionDatabase,
    #[error("unsupported file version database schema version: {found}")]
    UnsupportedSchemaVersion { found: i32 },
    #[error("file version content does not match ID {}", version.as_str())]
    ContentMismatch { version: FileVersionId },
    #[error("file version {} is {size_bytes} bytes, exceeding the limit of {max_bytes} bytes", version.as_str())]
    TooLarge {
        version: FileVersionId,
        size_bytes: usize,
        max_bytes: usize,
    },
    #[error("file version database error: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("could not read file version: {0}")]
    Io(#[from] io::Error),
}

impl From<DatabaseOpenError> for FileVersionError {
    fn from(error: DatabaseOpenError) -> Self {
        match error {
            DatabaseOpenError::InvalidPath => Self::InvalidPath,
            DatabaseOpenError::ForeignDatabase => Self::NotVersionDatabase,
            DatabaseOpenError::UnsupportedSchemaVersion { found } => {
                Self::UnsupportedSchemaVersion { found }
            }
            DatabaseOpenError::Sqlite(error) => Self::Sqlite(error),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sqlite_full_rolls_back_new_version_and_preserves_existing_bytes()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let mut store = FileVersionStore::open(dir.path().join("versions.sqlite3"))?;
        let existing = store.put(b"before publication")?;
        let pages: i64 = store
            .connection
            .pragma_query_value(None, "page_count", |row| row.get(0))?;
        store
            .connection
            .pragma_update(None, "max_page_count", pages)?;
        let bytes = "é\\\"".repeat(CHUNK_BYTES);
        let missing = FileVersionId::from_blake3(blake3::hash(bytes.as_bytes()));
        let error = store
            .put(bytes.as_bytes())
            .expect_err("page limit must exhaust the database");
        assert!(
            matches!(error, FileVersionError::Sqlite(rusqlite::Error::SqliteFailure(failure, _)) if failure.code == rusqlite::ErrorCode::DiskFull)
        );
        assert_eq!(store.load(&missing)?, None);
        assert_eq!(
            store.load(&existing)?.as_deref(),
            Some(b"before publication".as_slice())
        );
        Ok(())
    }
}
