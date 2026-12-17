use std::error::Error;
use std::fmt;
use std::path::{Component, Path, PathBuf};

/// Непустой путь относительно корня текущего проекта.
///
/// Сравнение лексическое и чувствительное к регистру. Вызывающий код приводит
/// пути события и правила к одному представлению с учётом файловой системы,
/// включая символические ссылки и алиасы путей. Тип не обращается к диску.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectPath(PathBuf);

impl ProjectPath {
    /// Убирает начальный `.`. Запрещает `..`, абсолютные пути и префиксы
    /// диска в синтаксисе текущей платформы.
    pub fn new(path: impl AsRef<Path>) -> Result<Self, InvalidProjectPath> {
        let path = path.as_ref();
        let relative = path.strip_prefix(".").unwrap_or(path);
        let mut has_name = false;
        for component in relative.components() {
            match component {
                Component::Normal(_) => has_name = true,
                Component::CurDir => (),
                Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                    return Err(InvalidProjectPath { path: path.into() });
                }
            }
        }
        if !has_name {
            return Err(InvalidProjectPath { path: path.into() });
        }
        Ok(Self(relative.into()))
    }

    pub fn as_path(&self) -> &Path {
        &self.0
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InvalidProjectPath {
    pub path: PathBuf,
}

impl fmt::Display for InvalidProjectPath {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "invalid project-relative path: {:?}", self.path)
    }
}

impl Error for InvalidProjectPath {}

/// Поддерживаемые точки наблюдения и проверки в runtime.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    BeforeWrite(ProjectPath),
    AfterWrite(ProjectPath),
    TaskFinished,
}
