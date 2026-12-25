//! Хранилище неизменяемых объектов среды: содержимо-адресованные файлы в
//! `objects/` и неопубликованные данные в `tmp/`.
//!
//! Порядок публикации из «Запись и восстановление» `docs/environment-storage.md`:
//! байты пишутся во временный файл на том же томе, проверяются размер и хеш,
//! затем файл устойчиво публикуется атомарным переименованием, и только после
//! этого вызывающий код фиксирует ссылку в SQLite. Сбой до фиксации может
//! оставить лишний объект, но не публикацию ссылки на временный файл.

use std::{
    fs,
    io::{self, Write as _},
    path::PathBuf,
};

use super::EnvironmentRoot;
use super::error::EnvironmentError;
use super::ids::ObjectId;

/// Незавершённая запись объекта: временный файл уже существует.
pub struct PendingObject {
    path: PathBuf,
    hash: blake3::Hasher,
    bytes: u64,
}

impl EnvironmentRoot {
    /// Открывает запись объекта: байты попадают в `tmp/`, хеш считается
    /// по мере записи.
    pub fn begin_object(&self) -> io::Result<PendingObject> {
        // The file must survive the builder handle: publication and abort
        // below work by path.
        let file = tempfile::Builder::new()
            .disable_cleanup(true)
            .tempfile_in(self.tmp_path())?;
        let path = file.path().to_path_buf();
        Ok(PendingObject {
            path,
            hash: blake3::Hasher::new(),
            bytes: 0,
        })
    }

    /// Читает опубликованный объект целиком, проверяя его ID. Отсутствие
    /// объекта даёт [`EnvironmentError::ObjectMissing`]; расхождение байтов
    /// с ID — [`EnvironmentError::ObjectCorrupt`].
    pub fn read_object(&self, id: &ObjectId) -> Result<Vec<u8>, EnvironmentError> {
        let path = EnvironmentRoot::object_path(self, id);
        let bytes = fs::read(&path).map_err(|error| {
            if error.kind() == io::ErrorKind::NotFound {
                EnvironmentError::ObjectMissing { id: id.clone() }
            } else {
                EnvironmentError::ObjectUnavailable {
                    id: id.clone(),
                    source: error,
                }
            }
        })?;
        let hash = blake3::hash(&bytes);
        if ObjectId::from_blake3(&hash) != *id {
            return Err(EnvironmentError::ObjectCorrupt { id: id.clone() });
        }
        Ok(bytes)
    }

    /// Читает страницу опубликованного объекта: не больше `limit` байтов с
    /// позиции `offset`. Страница за концом объекта пуста. Хеш на странице
    /// не проверяется: целостность проверяет [`Self::read_object`].
    pub fn read_object_page(
        &self,
        id: &ObjectId,
        offset: u64,
        limit: usize,
    ) -> Result<Vec<u8>, EnvironmentError> {
        use std::io::{Read as _, Seek as _};
        let unavailable = |error: io::Error| {
            if error.kind() == io::ErrorKind::NotFound {
                EnvironmentError::ObjectMissing { id: id.clone() }
            } else {
                EnvironmentError::ObjectUnavailable {
                    id: id.clone(),
                    source: error,
                }
            }
        };
        let mut file =
            fs::File::open(EnvironmentRoot::object_path(self, id)).map_err(unavailable)?;
        file.seek(io::SeekFrom::Start(offset))
            .map_err(unavailable)?;
        let mut page = Vec::new();
        file.take(limit as u64)
            .read_to_end(&mut page)
            .map_err(unavailable)?;
        Ok(page)
    }

    /// Показывает, опубликован ли объект; ссылку на отсутствующий объект
    /// фиксировать нельзя.
    pub fn has_object(&self, id: &ObjectId) -> Result<bool, EnvironmentError> {
        let path = EnvironmentRoot::object_path(self, id);
        path.symlink_metadata()
            .map(|meta| meta.is_file())
            .map_err(|error| EnvironmentError::ObjectUnavailable {
                id: id.clone(),
                source: error,
            })
    }
}

impl PendingObject {
    /// Дописывает байты в временный файл.
    pub fn write(&mut self, bytes: &[u8]) -> io::Result<()> {
        self.hash.update(bytes);
        self.bytes = self.bytes.saturating_add(bytes.len() as u64);
        std::fs::File::options()
            .append(true)
            .open(&self.path)?
            .write_all(bytes)
    }

    /// Публично публикует объект атомарным переименованием и возвращает его ID.
    ///
    /// Повторная публикация тех же байтов безвредна: путь определяется
    /// содержимым, а `rename` поверх существующего объекта заменяет его
    /// теми же байтами. Если под этим ID уже опубликованы другие байты,
    /// объект остаётся прежним, и возвращается
    /// [`EnvironmentError::ObjectMismatch`].
    pub fn publish(self, root: &EnvironmentRoot) -> Result<ObjectId, EnvironmentError> {
        let id = ObjectId::from_blake3(&self.hash.finalize());
        let target = EnvironmentRoot::object_path(root, &id);
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent)?;
        }
        if target.symlink_metadata().is_ok() {
            // Existing object: verify the bytes match before discarding ours.
            let existing = root.read_object(&id)?;
            let written = fs::read(&self.path)?;
            if existing != written {
                return Err(EnvironmentError::ObjectMismatch { id });
            }
            fs::remove_file(&self.path)?;
            return Ok(id);
        }
        // Same-volume atomic publication; the bytes appear under the final
        // name only after the full file is on disk.
        fs::rename(&self.path, &target)?;
        agentor_diagnostics::debug!(event = "object_published", id = %id, bytes = self.bytes);
        Ok(id)
    }

    /// Отменяет запись: временный файл удаляется, ничего не публикуется.
    pub fn abort(self) -> io::Result<()> {
        drop(self.hash);
        fs::remove_file(&self.path)
    }
}
