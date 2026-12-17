use std::path::{Path, PathBuf};

use thiserror::Error;

use crate::WorkspaceRoot;
use crate::snapshot_capture::{SnapshotCaptureError, SnapshotReader};

/// Относительный путь к файлу снимка: UTF-8, разделитель `/` на всех платформах.
/// Сравнение лексикографическое по байтам UTF-8, с учётом регистра и без нормализации Unicode.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SnapshotPath(String);

impl SnapshotPath {
    /// Проверяет исходное написание без нормализации пути.
    /// Запрещены пустые компоненты, `.` и `..`, обратная косая черта, управляющие
    /// символы ASCII, специальные символы и имена устройств Windows, пробел
    /// и точка в конце компонента. Метаданные `.git` не входят в снимок.
    pub fn new(path: impl AsRef<Path>) -> Result<Self, InvalidSnapshotPath> {
        let path = path.as_ref();
        if let Some(text) = path.to_str()
            && text.split('/').all(ordinary_component)
        {
            return Ok(Self(text.to_owned()));
        }
        Err(InvalidSnapshotPath {
            path: path.to_owned(),
        })
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub fn as_path(&self) -> &Path {
        Path::new(self.as_str())
    }
}

fn ordinary_component(component: &str) -> bool {
    if component.is_empty()
        || component.eq_ignore_ascii_case(".git")
        || component.ends_with(['.', ' '])
        || component
            .bytes()
            .any(|byte| byte.is_ascii_control() || b"\\<>:\"|?*".contains(&byte))
    {
        return false;
    }

    // Win32 распознаёт имена устройств даже с расширением, например NUL.txt.
    let stem = component
        .split_once('.')
        .map_or(component, |(stem, _)| stem)
        .trim_end_matches(' ')
        .to_ascii_uppercase();
    !matches!(
        stem.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
    ) && !stem
        .strip_prefix("COM")
        .or_else(|| stem.strip_prefix("LPT"))
        .is_some_and(|number| {
            matches!(number.as_bytes(), [b'1'..=b'9']) || matches!(number, "¹" | "²" | "³")
        })
}

#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[error("snapshot path must name a file using unambiguous relative UTF-8 components: {path:?}")]
pub struct InvalidSnapshotPath {
    pub path: PathBuf,
}

/// Состояние файла, предоставленное вызывающим кодом.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SnapshotChange {
    /// Полное содержимое файла, включая пустой файл и двоичные данные.
    Contents(Vec<u8>),
    /// Файл отсутствует в снимке и подлежит удалению при воспроизведении.
    Delete,
}

/// Состояние файла по одному относительному пути.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SnapshotEntry {
    pub path: SnapshotPath,
    pub change: SnapshotChange,
}

/// Неизменяемый план воспроизведения переданных состояний файлов.
/// Проверки структуры плана лексические и одинаковы на всех платформах.
/// Применимость к целевому дереву проверяет исполнитель: например, регистр,
/// нормализация Unicode, короткие имена Windows и ссылки могут сделать разные
/// пути эквивалентными.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SnapshotPlan {
    entries: Vec<SnapshotEntry>,
}

impl SnapshotPlan {
    /// Принимает владение записями; пустой план допустим. Любой указанный путь
    /// считается путём файла, в том числе при удалении. Дубликаты и пути внутри
    /// другого указанного файла отклоняются. Файловый ввод-вывод не выполняется.
    pub fn new(
        entries: impl IntoIterator<Item = SnapshotEntry>,
    ) -> Result<Self, SnapshotPlanError> {
        let mut entries: Vec<_> = entries.into_iter().collect();
        entries.sort_unstable_by(|left, right| left.path.cmp(&right.path));

        for pair in entries.windows(2) {
            if pair[0].path == pair[1].path {
                return Err(SnapshotPlanError::Duplicate {
                    path: pair[0].path.clone(),
                });
            }
        }

        for entry in &entries {
            let path = entry.path.as_str();
            for (separator, _) in path.match_indices('/') {
                let ancestor = &path[..separator];
                if let Ok(index) =
                    entries.binary_search_by(|entry| entry.path.as_str().cmp(ancestor))
                {
                    return Err(SnapshotPlanError::FileDirectoryConflict {
                        file: entries[index].path.clone(),
                        descendant: entry.path.clone(),
                    });
                }
            }
        }

        Ok(Self { entries })
    }

    /// Читает явный список файлов относительно одного корня. Размер всех
    /// возвращённых данных ограничен `max_bytes`; пустые файлы и удаления
    /// не расходуют лимит. Частичный план при ошибке не возвращается.
    ///
    /// Проверяет каждый компонент пути, включая компоненты корня, без
    /// разыменования конечного компонента. Символьные ссылки, точки повторного
    /// анализа Windows и неподходящие типы файлов отклоняются. `Delete` означает,
    /// что ОС сообщила об отсутствии компонента внутри проверенного каталога.
    /// Отсутствующий корень, ошибки доступа и ошибки чтения возвращаются явно.
    /// Метаданные `.git` исключены правилами [`SnapshotPath`]. На Windows метод
    /// также отклоняет короткие имена, разрешённые ОС в `.git`.
    ///
    /// Проверки и чтение не атомарны: `WorkspaceRoot` хранит путь, а не дескриптор
    /// каталога. При конкурентной замене компонентов проверенный путь может
    /// измениться до открытия, например указать за пределы корня или на
    /// специальный файл. Содержимое и отсутствие файлов также могут меняться
    /// во время сбора. Метод предназначен для доверенного дерева; для
    /// согласованного снимка нужны гарантии отсутствия конкурентных изменений.
    pub fn capture(
        root: &WorkspaceRoot,
        paths: impl IntoIterator<Item = SnapshotPath>,
        max_bytes: usize,
    ) -> Result<Self, SnapshotCaptureError> {
        let mut plan = Self::new(paths.into_iter().map(|path| SnapshotEntry {
            path,
            change: SnapshotChange::Delete,
        }))?;
        let mut reader = SnapshotReader::new(root, max_bytes)?;
        for entry in &mut plan.entries {
            entry.change = reader.read_change(&entry.path)?;
        }
        Ok(plan)
    }

    /// Возвращает записи в возрастающем порядке путей независимо от порядка ввода.
    pub fn entries(&self) -> &[SnapshotEntry] {
        &self.entries
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum SnapshotPlanError {
    #[error("duplicate snapshot path {path:?}")]
    Duplicate { path: SnapshotPath },
    #[error("snapshot path {file:?} is a file but is also a parent of {descendant:?}")]
    FileDirectoryConflict {
        file: SnapshotPath,
        descendant: SnapshotPath,
    },
}
