use std::fmt;
use std::fs::{self, File, Metadata};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};

use agentor_workspace::SnapshotDifference;
use tempfile::NamedTempFile;

use crate::snapshot_publication::{
    SnapshotPublicationError, check_target, is_link, validate_modify,
};
use crate::text::text_line;
use crate::{
    Hashline, HashlineError, HashlineReplacement, MergeConflict, MergeSnapshots, Replacement,
    Workspace, merge_text, replacement,
};

mod rename;
mod streamed;
pub use streamed::{EditFile, EditPage, EditViewLine, LineEdit, PlannedEdit, StreamEdit};
#[cfg(feature = "builtin")]
pub(crate) use streamed::{EditFileVersion, OutsideSnapshot};

// Координирует проверку и публикацию даже для независимо созданных Workspace.
static COMMIT: Mutex<()> = Mutex::new(());

/// Полное чтение обычного UTF-8 файла для строгой правки. Снимок привязан к корню
/// workspace и пути; при проверке сравниваются все прочитанные байты.
#[derive(Debug)]
pub struct FileSnapshot {
    root: PathBuf,
    path: PathBuf,
    text: String,
    strict_snapshot_path: bool,
}

impl FileSnapshot {
    /// Точные исходные байты в UTF-8, включая BOM и переводы строк.
    pub fn text(&self) -> &str {
        &self.text
    }

    /// Возвращает точный текст снимка без копирования.
    pub fn into_text(self) -> String {
        self.text
    }
}

/// Подтверждённый результат редактора: путь относительно корня и точный UTF-8 текст.
/// При строгой правке с идентичным результатом подтверждает проверку снимка без перезаписи.
#[derive(Debug)]
pub struct ConfirmedWrite {
    path: PathBuf,
    text: String,
}

impl ConfirmedWrite {
    pub fn into_parts(self) -> (PathBuf, String) {
        (self.path, self.text)
    }
}

/// Подтверждённая правка с точными текстами для журнала изменений.
#[derive(Debug)]
pub struct ConfirmedEdit {
    before: String,
    write: ConfirmedWrite,
}

impl ConfirmedEdit {
    /// Возвращает путь относительно workspace, проверенный перед записью текст и итог.
    /// При отсутствии изменений обе версии равны; файл не переписан.
    pub fn into_parts(self) -> (PathBuf, String, String) {
        let (path, after) = self.write.into_parts();
        (path, self.before, after)
    }
}

/// Условие публикации полного содержимого файла.
#[derive(Clone, Copy, Debug, Default)]
pub enum WriteMode<'a> {
    #[default]
    Create,
    Replace(&'a FileSnapshot),
}

/// Ошибка изменения файла. Индексы замен считаются с нуля, номера строк — с единицы.
#[derive(Debug)]
pub enum MutationError {
    StaleRead,
    IncompleteRead,
    AlreadyExists,
    /// Публикация запрещена декларативным `BeforeWrite`; причины из реестра не возвращаются.
    BeforeWriteDenied {
        path: PathBuf,
    },
    EmptyMatch {
        index: usize,
    },
    MatchNotFound {
        index: usize,
    },
    /// Строки начала первых двух совпадений. Могут совпадать.
    AmbiguousMatch {
        index: usize,
        lines: [usize; 2],
    },
    OverlappingMatch {
        index: usize,
    },
    Io(io::Error),
}

impl fmt::Display for MutationError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::StaleRead => {
                formatter.write_str("stale_read: path or contents changed; read the file again")
            }
            Self::IncompleteRead => formatter.write_str(
                "write replacement requires a complete read; continue read with for_edit:true and the same snapshot_id, or use edit",
            ),
            Self::AlreadyExists => formatter.write_str("target already exists"),
            Self::BeforeWriteDenied { path } => {
                write!(
                    formatter,
                    "before_write_denied: write to {path:?} denied by a hook"
                )
            }
            Self::EmptyMatch { index } => {
                write!(formatter, "replacement {index} has an empty old fragment")
            }
            Self::MatchNotFound { index } => write!(formatter, "replacement {index} was not found"),
            Self::AmbiguousMatch { index, lines } => write!(
                formatter,
                "replacement {index} is ambiguous (lines {lines:?})"
            ),
            Self::OverlappingMatch { index } => write!(
                formatter,
                "replacement {index} overlaps another replacement"
            ),
            Self::Io(error) => error.fmt(formatter),
        }
    }
}

impl std::error::Error for MutationError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(error) => Some(error),
            _ => None,
        }
    }
}

impl From<io::Error> for MutationError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

/// Ошибка opt-in правки с трёхсторонним объединением.
#[derive(Debug)]
pub enum AutoMergeError {
    /// Текущие и предложенные изменения несовместимы; файл не записан.
    Conflict(MergeConflict),
    /// Ошибка точной замены, проверки снимка или файловой операции.
    Mutation(MutationError),
}

impl fmt::Display for AutoMergeError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Conflict(error) => error.fmt(formatter),
            Self::Mutation(error) => error.fmt(formatter),
        }
    }
}

impl std::error::Error for AutoMergeError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Conflict(error) => Some(error),
            Self::Mutation(error) => Some(error),
        }
    }
}

impl From<MutationError> for AutoMergeError {
    fn from(error: MutationError) -> Self {
        Self::Mutation(error)
    }
}

/// Условие публикации правки Hashline на основе прочитанного снимка.
#[derive(Clone, Copy, Debug, Default)]
pub enum HashlineEditMode {
    /// Любое отличие от исходного снимка даёт `stale_read`.
    #[default]
    Strict,
    /// Трёхстороннее объединение. `max_bytes` ограничивает размер свежего снимка.
    AutoMerge { max_bytes: usize },
}

/// Ошибка проверки или публикации правки Hashline.
#[derive(Debug)]
pub enum HashlineEditError {
    /// Правка неприменима к исходному снимку.
    Hashline(HashlineError),
    /// Исходный путь или версия изменились либо файловая операция не удалась.
    Mutation(MutationError),
    /// Текущие и предложенные изменения несовместимы.
    Conflict(MergeConflict),
}

impl fmt::Display for HashlineEditError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Hashline(error) => error.fmt(formatter),
            Self::Mutation(error) => error.fmt(formatter),
            Self::Conflict(error) => error.fmt(formatter),
        }
    }
}

impl std::error::Error for HashlineEditError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Hashline(error) => Some(error),
            Self::Mutation(error) => Some(error),
            Self::Conflict(error) => Some(error),
        }
    }
}

impl Workspace {
    /// Читает файл целиком в память для последующего `edit` или `write` с `Replace`.
    /// Отклоняет конечные ссылки, нештатные типы файлов, NUL и невалидный UTF-8.
    /// Снимок принадлежит вызывающему коду; `read` с диапазоном строк не выдаёт снимок.
    pub fn read_for_edit(&self, path: impl AsRef<Path>) -> Result<FileSnapshot, MutationError> {
        self.capture_snapshot(path.as_ref(), None)
    }

    /// Reads an exact snapshot without buffering more than `max_bytes + 1` bytes.
    pub fn read_for_edit_limited(
        &self,
        path: impl AsRef<Path>,
        max_bytes: usize,
    ) -> Result<FileSnapshot, MutationError> {
        self.capture_snapshot(path.as_ref(), Some(max_bytes))
    }

    fn capture_snapshot(
        &self,
        path: &Path,
        limit: Option<usize>,
    ) -> Result<FileSnapshot, MutationError> {
        let path = self.mutation_path(path)?;
        Ok(self.capture_snapshot_at(path, limit)?)
    }

    fn capture_snapshot_at(&self, path: PathBuf, limit: Option<usize>) -> io::Result<FileSnapshot> {
        let (mut file, metadata) = open_regular(&path)?;
        let mut bytes = Vec::new();
        if let Some(limit) = limit {
            file.take((limit as u64).saturating_add(1))
                .read_to_end(&mut bytes)?;
            if bytes.len() > limit {
                agentor_diagnostics::warn!(event = "edit_snapshot_rejected", reason = "file_exceeds_limit", path = %path.display(), limit_bytes = limit, file_bytes_at_open = metadata.len(), bytes_read = bytes.len());
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("file exceeds the edit snapshot limit of {limit} bytes"),
                ));
            }
        } else {
            file.read_to_end(&mut bytes)?;
        }
        let text = text_line(&bytes)?.to_owned();
        Ok(FileSnapshot {
            root: self.root().to_path_buf(),
            path,
            text,
            strict_snapshot_path: false,
        })
    }

    /// Явно публикует ровно один `Modify` из строгого preflight
    /// [`agentor_workspace::SnapshotPlan::preflight_strict_transfer`]. `max_bytes`
    /// ограничивает каждую из двух версий и чтение текущего файла. Точные тексты
    /// до и после возвращаются в [`ConfirmedEdit`] для записи истории вызывающим кодом.
    ///
    /// Проверяет наличие обычного файла и точное совпадение с `before` без
    /// преобразования текста. Отклоняет символьные ссылки и точки повторной обработки
    /// на всём пути, включая компоненты канонического корня, а также пути к `.git`.
    /// Уже записанное `after` считается устаревшим `before`.
    ///
    /// Перед заменой путь и байты проверяются повторно под блокировкой редактора.
    /// Как и [`Workspace::write`], операция не является межпроцессным CAS: внешний
    /// процесс может заменить компоненты пути или файл между проверками и записью.
    /// Равные байты не гарантируют идентичность файлового объекта. Жёсткие ссылки на
    /// прежний объект не меняются. Повторных попыток и пакетной записи нет.
    pub fn publish_snapshot_modify(
        &self,
        difference: SnapshotDifference<'_>,
        max_bytes: usize,
    ) -> Result<ConfirmedEdit, SnapshotPublicationError> {
        let (before, after) = validate_modify(difference.transition, max_bytes)?;

        let path = difference.path.as_path();
        check_target(self.root(), path).map_err(stale_target)?;
        let mut current = self.read_for_edit_limited(path, max_bytes)?;
        if current.text().as_bytes() != before {
            return Err(MutationError::StaleRead.into());
        }
        current.strict_snapshot_path = true;
        let write = self.write_confirmed(path, after.to_owned(), WriteMode::Replace(&current))?;
        Ok(ConfirmedEdit {
            before: current.into_text(),
            write,
        })
    }

    /// Deletes only the exact text version approved by the caller.
    pub fn publish_snapshot_delete(
        &self,
        path: &agentor_workspace::SnapshotPath,
        before: &[u8],
        max_bytes: usize,
    ) -> Result<(), MutationError> {
        let path = path.as_path();
        let _commit = commit_lock()?;
        check_target(self.root(), path).map_err(stale_target)?;
        let mut current = self.read_for_edit_limited(path, max_bytes)?;
        if current.text().as_bytes() != before {
            return Err(MutationError::StaleRead);
        }
        current.strict_snapshot_path = true;
        self.check_before_write(self.relative(&current.path)?)?;
        self.verify_snapshot_path(path, &current)?;
        verify_contents(&current)?;
        fs::remove_file(&current.path)?;
        Ok(())
    }

    /// Only the model's create operation may implicitly create directories.
    /// Validate the final target and all missing prefixes before the first mkdir.
    #[cfg(feature = "builtin")]
    pub(crate) fn create_with_parents(
        &self,
        path: &Path,
        text: String,
    ) -> Result<ConfirmedWrite, MutationError> {
        text_line(text.as_bytes())?;
        let (parent, name) = self.mutation_parts(path)?;
        if path.as_os_str().as_encoded_bytes().contains(&0)
            || path
                .components()
                .any(|c| c == std::path::Component::ParentDir)
        {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "invalid write path").into());
        }
        let mut missing = Vec::new();
        let mut ancestor = parent.as_path();
        loop {
            match fs::symlink_metadata(ancestor) {
                Ok(_) => break,
                Err(e) if e.kind() == io::ErrorKind::NotFound => {
                    let Some(component) = ancestor.file_name() else {
                        return Err(e.into());
                    };
                    missing.push(component);
                    ancestor = ancestor.parent().ok_or(e)?;
                }
                Err(e) => return Err(e.into()),
            }
        }
        let base = ancestor.canonicalize()?;
        if !fs::metadata(&base)?.is_dir() {
            return Err(io::Error::new(io::ErrorKind::NotADirectory, "file parent").into());
        }
        let mut target = base.clone();
        target.extend(missing.iter().rev());
        target.push(name);
        let key = self.relative(&target)?;
        match check_target(self.root(), key) {
            Ok(()) => return Err(MutationError::AlreadyExists),
            Err(e) if e.kind() == io::ErrorKind::NotFound => (),
            Err(e) => return Err(e.into()),
        }
        self.check_before_write(key)?;
        if !missing.is_empty() {
            let mut prefix = base;
            let mut directories = Vec::new();
            for component in missing.into_iter().rev() {
                prefix.push(component);
                if prefix.starts_with(self.root()) {
                    self.check_before_write(self.relative(&prefix)?)?;
                }
                directories.push(prefix.clone());
            }
            let _commit = commit_lock()?;
            if self.file_tool_path(path)? != target {
                return Err(MutationError::StaleRead);
            }
            for directory in directories {
                match check_target(self.root(), &directory) {
                    Ok(()) if directory.is_dir() => (),
                    Ok(()) => return Err(MutationError::AlreadyExists),
                    Err(error) if error.kind() == io::ErrorKind::NotFound => {
                        fs::create_dir(directory)?
                    }
                    Err(error) => return Err(error.into()),
                }
            }
        }
        self.write_confirmed(target, text, WriteMode::Create)
    }

    /// Create missing components of an authorized directory, checking links,
    /// private paths and write hooks at each step. Never overwrite an entry.
    pub fn ensure_snapshot_directory(
        &self,
        path: &agentor_workspace::SnapshotPath,
    ) -> Result<(), MutationError> {
        self.ensure_directory(path.as_path())
    }

    fn ensure_directory(&self, path: &Path) -> Result<(), MutationError> {
        let mut prefix = PathBuf::new();
        for name in path {
            prefix.push(name);
            self.relative(&self.root().join(&prefix))?;
            match check_target(self.root(), &prefix) {
                Ok(()) => {
                    if !self.resolve(&prefix)?.is_dir() {
                        return Err(MutationError::AlreadyExists);
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::NotFound => self.create_directory(&prefix)?,
                Err(e) => return Err(e.into()),
            }
        }
        Ok(())
    }

    /// Creates a selected snapshot file under an existing, non-linked directory.
    pub fn publish_snapshot_create(
        &self,
        path: &agentor_workspace::SnapshotPath,
        after: &str,
    ) -> Result<(), MutationError> {
        let path = path.as_path();
        let parent = path.parent().unwrap_or(Path::new(""));
        check_target(self.root(), parent).map_err(stale_target)?;
        let target = self.mutation_path(path)?;
        let relative = self.relative(&target)?;
        self.check_before_write(relative)?;
        require_absent(&target)?;
        let staged = stage(&target, after)?;
        let _commit = commit_lock()?;
        check_target(self.root(), parent).map_err(stale_target)?;
        if self.mutation_path(path)? != target {
            return Err(MutationError::StaleRead);
        }
        self.check_before_write(relative)?;
        staged.persist_noclobber(&target).map_err(|error| {
            if error.error.kind() == io::ErrorKind::AlreadyExists {
                MutationError::AlreadyExists
            } else {
                error.error.into()
            }
        })?;
        Ok(())
    }

    /// Проверяет все буквальные замены на одном снимке, затем публикует результат.
    /// Совпадение каждого `old` должно быть единственным во всём снимке, а диапазоны
    /// не должны пересекаться. Байты вне замен сохраняются без преобразований.
    /// Гарантии записи и ограничения описаны в [`Workspace::write`].
    pub fn edit(
        &self,
        path: impl AsRef<Path>,
        snapshot: &FileSnapshot,
        changes: &[Replacement<'_>],
    ) -> Result<(), MutationError> {
        self.edit_confirmed(path, snapshot, changes).map(drop)
    }

    /// Выполняет [`Workspace::edit`] и возвращает точный результат без повторного чтения.
    pub fn edit_confirmed(
        &self,
        path: impl AsRef<Path>,
        snapshot: &FileSnapshot,
        changes: &[Replacement<'_>],
    ) -> Result<ConfirmedWrite, MutationError> {
        let text = replacement::apply(snapshot.text(), changes)?;
        self.write_confirmed(path, text, WriteMode::Replace(snapshot))
    }

    /// Применяет точные замены к `base`, объединяет их со свежим снимком (до `max_bytes`)
    /// и публикует результат, только если актуальный снимок всё ещё совпадает с файлом.
    /// Проверка принадлежности `base` пути и workspace предшествует чтению свежего снимка.
    /// Если результат равен свежему снимку, содержимое проверяется без перезаписи файла.
    /// Действуют гарантии и ограничения [`Workspace::write`]; повторных попыток нет.
    ///
    /// # Errors
    ///
    /// Несовместимые изменения дают [`AutoMergeError::Conflict`]. Если обнаружено,
    /// что цель или её содержимое изменились после чтения свежего снимка, возвращает
    /// [`MutationError::StaleRead`] в [`AutoMergeError::Mutation`].
    pub fn edit_auto_merge_confirmed(
        &self,
        path: impl AsRef<Path>,
        base: &FileSnapshot,
        changes: &[Replacement<'_>],
        max_bytes: usize,
    ) -> Result<ConfirmedEdit, AutoMergeError> {
        let path = path.as_ref();
        self.verify_snapshot_path(path, base)?;
        let proposed = replacement::apply(base.text(), changes)?;
        self.publish_merged_edit(path, base, &proposed, max_bytes)
    }

    /// Строит правку Hashline на `base` и публикует её для привязанного пути workspace.
    /// Возвращает проверенные перед публикацией байты и точный результат для истории.
    /// В режиме AutoMerge ссылки проверяются по `base`, а объединение выполняется со
    /// свежим снимком. Если результат совпадает с версией перед публикацией, файл
    /// не переписывается. Применяются гарантии [`Workspace::write`]; повторных попыток нет.
    pub fn edit_hashline_confirmed(
        &self,
        path: impl AsRef<Path>,
        base: &FileSnapshot,
        changes: &[HashlineReplacement<'_>],
        mode: HashlineEditMode,
    ) -> Result<ConfirmedEdit, HashlineEditError> {
        let path = path.as_ref();
        let proposed = Hashline::new(base.text())
            .apply(changes)
            .inspect_err(|error| agentor_diagnostics::warn!(event = "hashline_edit_rejected", path = %path.display(), error = ?error))
            .map_err(HashlineEditError::Hashline)?;
        match mode {
            HashlineEditMode::Strict => {
                let write = self
                    .write_confirmed(path, proposed.into_owned(), WriteMode::Replace(base))
                    .map_err(HashlineEditError::Mutation)?;
                Ok(ConfirmedEdit {
                    before: base.text().to_owned(),
                    write,
                })
            }
            HashlineEditMode::AutoMerge { max_bytes } => {
                self.verify_snapshot_path(path, base)
                    .map_err(HashlineEditError::Mutation)?;
                self.publish_merged_edit(path, base, &proposed, max_bytes)
                    .map_err(|error| match error {
                        AutoMergeError::Conflict(error) => HashlineEditError::Conflict(error),
                        AutoMergeError::Mutation(error) => HashlineEditError::Mutation(error),
                    })
            }
        }
    }

    // Вызывающий код уже проверил принадлежность base пути и workspace.
    fn publish_merged_edit(
        &self,
        path: &Path,
        base: &FileSnapshot,
        proposed: &str,
        max_bytes: usize,
    ) -> Result<ConfirmedEdit, AutoMergeError> {
        text_line(proposed.as_bytes()).map_err(MutationError::from)?;
        let current = self
            .capture_snapshot_at(base.path.clone(), Some(max_bytes))
            .map_err(stale_target)?;
        let merged = merge_text(MergeSnapshots {
            base: base.text(),
            current: current.text(),
            proposed,
        })
        .inspect_err(|_| agentor_diagnostics::warn!(event = "edit_merge_conflict", path = %path.display(), base_bytes = base.text().len(), current_bytes = current.text().len(), proposed_bytes = proposed.len()))
        .map_err(AutoMergeError::Conflict)?;
        let write =
            self.write_confirmed(path, merged.into_owned(), WriteMode::Replace(&current))?;
        Ok(ConfirmedEdit {
            before: current.into_text(),
            write,
        })
    }

    /// Публикует заданный UTF-8 текст без NUL; родительский каталог должен существовать.
    /// `Create` никогда не перезаписывает существующий элемент. `Replace` требует снимок
    /// этого пути и совпадение всех байтов непосредственно перед публикацией. Успешный
    /// вызов не обновляет снимок. Если результат идентичен снимку, файл не переписывается.
    /// Подключённые [`Workspace::with_write_hooks`] запреты проверяются только перед
    /// публикацией, после окончательной проверки пути и существования или версии цели.
    ///
    /// Внутри одного процесса проверки и публикации сериализованы. Временный файл
    /// находится в том же каталоге. Замена сохраняет обычные Unix-биты доступа, но
    /// меняет файловый объект: жёсткие ссылки, владелец, ACL, xattrs, потоки Windows
    /// и прочие метаданные не переносятся. Запись не гарантирует устойчивость при
    /// аварийном завершении ОС.
    ///
    /// Сравниваются путь и содержимое, без проверки истории или идентичности файлового
    /// объекта. Внешний процесс может изменить файл или подменить каталог между проверкой
    /// и публикацией. Эти операции не являются файловой песочницей или межпроцессным CAS.
    pub fn write(
        &self,
        path: impl AsRef<Path>,
        text: &str,
        mode: WriteMode<'_>,
    ) -> Result<(), MutationError> {
        self.write_text(path.as_ref(), text, mode).map(drop)
    }

    /// Предварительно проверяет путь для создания файла без записи или резервирования.
    /// При публикации [`Workspace::write`] повторяет проверки цели и запретов записи.
    pub fn check_create_path(&self, path: &Path) -> Result<(), MutationError> {
        let target = self.mutation_path(path)?;
        require_absent(&target)?;
        self.check_before_write(self.relative(&target)?)
    }

    /// Publishes bytes to a new workspace file, without replacing an existing target.
    pub fn create_binary_file(&self, path: &Path, bytes: &[u8]) -> Result<PathBuf, MutationError> {
        let target = self.mutation_path(path)?;
        let relative = self.relative(&target)?.to_path_buf();
        require_absent(&target)?;
        self.check_before_write(&relative)?;
        let staged = stage_bytes(&target, bytes)?;
        let _commit = commit_lock()?;
        if self.mutation_path(path)? != target {
            return Err(MutationError::StaleRead);
        }
        self.check_before_write(&relative)?;
        staged.persist_noclobber(&target).map_err(|error| {
            if error.error.kind() == io::ErrorKind::AlreadyExists {
                MutationError::AlreadyExists
            } else {
                error.error.into()
            }
        })?;
        Ok(relative)
    }

    /// Выполняет [`Workspace::write`] и возвращает путь и переданный редактору текст.
    pub fn write_confirmed(
        &self,
        path: impl AsRef<Path>,
        text: String,
        mode: WriteMode<'_>,
    ) -> Result<ConfirmedWrite, MutationError> {
        let path = self.write_text(path.as_ref(), &text, mode)?;
        Ok(ConfirmedWrite { path, text })
    }

    fn write_text(
        &self,
        path: &Path,
        text: &str,
        mode: WriteMode<'_>,
    ) -> Result<PathBuf, MutationError> {
        text_line(text.as_bytes())?;
        let (target, staged) = match mode {
            WriteMode::Create => {
                let target = self.mutation_path(path)?;
                require_absent(&target)?;
                let staged = stage(&target, text)?;
                (target, Some(staged))
            }
            WriteMode::Replace(snapshot) => {
                self.verify_snapshot_path(path, snapshot)?;
                let staged = (text != snapshot.text())
                    .then(|| stage(&snapshot.path, text))
                    .transpose()?;
                (snapshot.path.clone(), staged)
            }
        };
        let relative = self.relative(&target)?.to_path_buf();

        let _commit = commit_lock()?;
        let metadata = match mode {
            WriteMode::Create => {
                if self.mutation_path(path)? != target {
                    return Err(MutationError::StaleRead);
                }
                require_absent(&target)?;
                None
            }
            WriteMode::Replace(snapshot) => {
                self.verify_snapshot_path(path, snapshot)?;
                Some(verify_contents(snapshot).inspect_err(|_| agentor_diagnostics::warn!(event = "file_verification_failed", path = %relative.display()))?)
            }
        };
        let Some(staged) = staged else {
            agentor_diagnostics::info!(event = "file_unchanged", path = %relative.display());
            return Ok(relative);
        };

        self.check_before_write(&relative)?;
        if let Some(metadata) = metadata {
            preserve_permissions(&staged, &metadata)?;
            staged.persist(&target).map_err(|error| error.error)?;
        } else if let Err(error) = staged.persist_noclobber(&target) {
            return Err(if error.error.kind() == io::ErrorKind::AlreadyExists {
                MutationError::AlreadyExists
            } else {
                error.error.into()
            });
        }
        agentor_diagnostics::info!(event = "file_published", path = %relative.display(), bytes = text.len(), replaced = matches!(mode, WriteMode::Replace(_)));
        Ok(relative)
    }

    fn verify_snapshot_path(
        &self,
        path: &Path,
        snapshot: &FileSnapshot,
    ) -> Result<(), MutationError> {
        if snapshot.strict_snapshot_path {
            check_target(self.root(), path).map_err(stale_target)?;
        }
        if self.root() != snapshot.root
            || self.mutation_path(path).map_err(stale_target)? != snapshot.path
        {
            agentor_diagnostics::warn!(event = "file_verification_failed", reason = "snapshot_path_mismatch", path = %path.display());
            return Err(MutationError::StaleRead);
        }
        Ok(())
    }
}

fn commit_lock() -> io::Result<MutexGuard<'static, ()>> {
    COMMIT
        .lock()
        .map_err(|_| io::Error::other("file commit lock poisoned"))
}

fn require_absent(path: &Path) -> Result<(), MutationError> {
    match fs::symlink_metadata(path) {
        Ok(_) => Err(MutationError::AlreadyExists),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.into()),
    }
}

fn stage(target: &Path, text: &str) -> io::Result<NamedTempFile> {
    stage_bytes(target, text.as_bytes())
}

fn stage_bytes(target: &Path, bytes: &[u8]) -> io::Result<NamedTempFile> {
    let parent = target
        .parent()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "expected a file parent"))?;
    let mut staged = NamedTempFile::new_in(parent)?;
    staged.write_all(bytes)?;
    staged.as_file().sync_all()?;
    Ok(staged)
}

fn stale_target(error: io::Error) -> MutationError {
    match error.kind() {
        io::ErrorKind::NotFound | io::ErrorKind::NotADirectory | io::ErrorKind::InvalidInput => {
            MutationError::StaleRead
        }
        _ => error.into(),
    }
}

fn open_regular(path: &Path) -> io::Result<(File, Metadata)> {
    // Не открываем FIFO, устройства и конечные ссылки.
    require_regular(&fs::symlink_metadata(path)?)?;
    let file = File::open(path)?;
    let metadata = file.metadata()?;
    require_regular(&metadata)?;
    Ok((file, metadata))
}

fn require_regular(metadata: &Metadata) -> io::Result<()> {
    if is_link(metadata) || !metadata.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "expected a regular file",
        ));
    }
    Ok(())
}

fn verify_contents(snapshot: &FileSnapshot) -> Result<Metadata, MutationError> {
    let (file, metadata) = open_regular(&snapshot.path).map_err(stale_target)?;
    let mut bytes = Vec::new();
    file.take(snapshot.text.len() as u64 + 1)
        .read_to_end(&mut bytes)?;
    if bytes != snapshot.text.as_bytes() {
        return Err(MutationError::StaleRead);
    }
    Ok(metadata)
}

fn preserve_permissions(staged: &NamedTempFile, metadata: &Metadata) -> io::Result<()> {
    let permissions = metadata.permissions();
    if permissions.readonly() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "read-only target",
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if permissions.mode() & 0o7000 != 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "special Unix permission bits",
            ));
        }
    }
    staged.as_file().set_permissions(permissions)
}
