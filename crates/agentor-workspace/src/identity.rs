use std::fmt;
use std::io;
use std::path::{Path, PathBuf};

use thiserror::Error;

/// Прикладной ID, независимый от пути, Git и размещения агента.
/// Вызывающий код назначает, сохраняет и повторно использует ID.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct WorkspaceId(String);

impl WorkspaceId {
    /// Принимает непустую строку без пробельных и управляющих символов.
    /// Регистр и исходное представление строки сохраняются.
    pub fn new(value: impl Into<String>) -> Result<Self, InvalidWorkspaceId> {
        let value = value.into();
        if value.is_empty()
            || value
                .chars()
                .any(|ch| ch.is_whitespace() || ch.is_control())
        {
            return Err(InvalidWorkspaceId { value });
        }
        Ok(Self(value))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for WorkspaceId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[error("workspace ID must be nonempty and contain no whitespace or control characters: {value:?}")]
pub struct InvalidWorkspaceId {
    pub value: String,
}

/// Абсолютный канонический путь к каталогу, существовавшему при создании значения.
/// Значение не удерживает каталог открытым и не проверяет пути к его содержимому.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct WorkspaceRoot(PathBuf);

impl WorkspaceRoot {
    /// Разрешает относительный путь от текущего каталога, следует по ссылкам и
    /// сохраняет канонический путь в нативном представлении ОС.
    pub fn new(path: impl AsRef<Path>) -> Result<Self, WorkspaceRootError> {
        let path = path.as_ref();
        let inspect_error = |source| WorkspaceRootError::Inspect {
            path: path.to_owned(),
            source,
        };
        let root = path.canonicalize().map_err(inspect_error)?;
        if !root.metadata().map_err(inspect_error)?.is_dir() {
            return Err(WorkspaceRootError::NotDirectory { path: root });
        }
        Ok(Self(root))
    }

    pub fn as_path(&self) -> &Path {
        &self.0
    }
}

impl AsRef<Path> for WorkspaceRoot {
    fn as_ref(&self) -> &Path {
        self.as_path()
    }
}

#[derive(Debug, Error)]
pub enum WorkspaceRootError {
    /// ОС не смогла разрешить путь или прочитать метаданные цели.
    #[error("cannot inspect workspace root {path:?}: {source}")]
    Inspect {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    /// Канонический путь существует, но указывает не на каталог.
    #[error("workspace root is not a directory: {path:?}")]
    NotDirectory { path: PathBuf },
}
