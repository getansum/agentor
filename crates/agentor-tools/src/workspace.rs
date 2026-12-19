use std::fmt;
use std::fs::{self, File};
use std::io::{self, BufReader};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use agentor_hooks::{Event, EventOrigin, HookRegistry, ProjectPath, RestrictionDecision};

use crate::MutationError;

/// Корень для чтения, поиска и правки. Пути могут быть абсолютными или относительными к корню.
/// Относительные пути с `..` и цели за пределами корня запрещены.
/// Проверка путей не заменяет изоляцию файловой системы при конкурентном изменении ссылок.
#[derive(Clone)]
pub struct Workspace {
    root: PathBuf,
    write_hooks: Option<Arc<HookRegistry>>,
}

impl fmt::Debug for Workspace {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Workspace")
            .field("root", &self.root)
            .field("has_write_hooks", &self.write_hooks.is_some())
            .finish()
    }
}

impl Workspace {
    pub fn new(root: impl AsRef<Path>) -> io::Result<Self> {
        let root = root.as_ref().canonicalize()?;
        if !fs::metadata(&root)?.is_dir() {
            return Err(io::Error::new(
                io::ErrorKind::NotADirectory,
                "workspace root",
            ));
        }
        Ok(Self {
            root,
            write_hooks: None,
        })
    }

    /// Подключает декларативные запреты `BeforeWrite` из явно выбранного реестра.
    /// Клоны workspace разделяют этот неизменяемый реестр. Доверие к конфигурации
    /// и обычные разрешения остаются ответственностью вызывающего кода.
    ///
    /// Сопоставление лексическое, по компонентам и с учётом регистра. Путь цели
    /// составляется из канонического родителя и переданного имени файла. Области
    /// правил должны использовать это написание: реестр не разрешает пути правил,
    /// не сопоставляет имена по файловому объекту и не распознаёт алиасы конечного
    /// имени (например, короткие имена Windows).
    pub fn with_write_hooks(mut self, registry: impl Into<Arc<HookRegistry>>) -> Self {
        self.write_hooks = Some(registry.into());
        self
    }

    pub(crate) fn check_before_write(&self, relative: &Path) -> Result<(), MutationError> {
        let Some(registry) = &self.write_hooks else {
            return Ok(());
        };
        let path = ProjectPath::new(relative)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error))?;
        let event = Event::BeforeWrite(path);
        let origin = EventOrigin::default();
        match registry.evaluate(&event, &origin).decision {
            RestrictionDecision::NoObjection => Ok(()),
            RestrictionDecision::Denied(restrictions) => {
                tracing::warn!(event = "write_hook_denied", path = %relative.display(), restrictions = restrictions.len());
                Err(MutationError::BeforeWriteDenied {
                    path: relative.to_path_buf(),
                })
            }
        }
    }

    /// Канонический корень, использованный при создании этого workspace.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Resolves an existing path within the workspace, excluding private Agentor state.
    pub fn resolve(&self, path: &Path) -> io::Result<PathBuf> {
        let path = self.absolute(path)?.canonicalize()?;
        self.relative(&path)?;
        Ok(path)
    }

    /// Checks that a selected file is inside the workspace, allowing an absent leaf.
    pub fn check_snapshot_path(&self, path: &agentor_workspace::SnapshotPath) -> io::Result<()> {
        let path = path.as_path();
        match self.resolve(path) {
            Ok(_) => Ok(()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                let target = self.mutation_path(path)?;
                self.relative(&target).map(drop)
            }
            Err(error) => Err(error),
        }
    }

    /// For snapshot reads only: a removed directory also means its children
    /// are absent. SnapshotPlan::capture still rejects links in every prefix.
    pub fn check_snapshot_source(&self, path: &agentor_workspace::SnapshotPath) -> io::Result<()> {
        self.relative(&self.root.join(path.as_path()))?;
        match self.check_snapshot_path(path) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            result => result,
        }
    }

    /// Разрешает только родительский каталог: конечный элемент может ещё не существовать.
    pub(crate) fn mutation_path(&self, path: &Path) -> io::Result<PathBuf> {
        let (parent, name) = self.mutation_parts(path)?;
        let parent = self.resolve(&parent)?;
        if !fs::metadata(&parent)?.is_dir() {
            return Err(io::Error::new(io::ErrorKind::NotADirectory, "file parent"));
        }
        Ok(parent.join(name))
    }

    /// Validate the entire name before creating any missing parent.
    pub(crate) fn mutation_parts(&self, path: &Path) -> io::Result<(PathBuf, PathBuf)> {
        let last = path
            .as_os_str()
            .as_encoded_bytes()
            .rsplit(|&byte| byte == b'/' || (cfg!(windows) && byte == b'\\'))
            .next();
        if matches!(last, Some(b"" | b"." | b"..")) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "expected a file path",
            ));
        }
        let path = self.absolute(path)?;
        let Some((parent, name)) = path.parent().zip(path.file_name()) else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "expected a file path",
            ));
        };
        #[cfg(windows)]
        if path.components().any(|component| {
            matches!(component, Component::Normal(name) if !ordinary_windows_name(name))
        }) {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "expected an ordinary Windows path"));
        }
        Ok((parent.to_owned(), name.into()))
    }

    fn absolute(&self, path: &Path) -> io::Result<PathBuf> {
        if path.is_absolute() {
            Ok(path.to_path_buf())
        } else if path
            .components()
            .all(|component| matches!(component, Component::Normal(_) | Component::CurDir))
        {
            Ok(self.root.join(path))
        } else {
            Err(outside_workspace())
        }
    }

    pub(crate) fn relative<'a>(&self, path: &'a Path) -> io::Result<&'a Path> {
        let relative = path
            .strip_prefix(&self.root)
            .map_err(|_| outside_workspace())?;
        if is_private_state(relative) {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "Agentor local state is private",
            ));
        }
        Ok(relative)
    }

    pub(crate) fn open_file(&self, path: &Path) -> io::Result<BufReader<File>> {
        Ok(BufReader::new(File::open(self.resolve_file(path)?)?))
    }

    /// Resolves a regular file within this workspace for a typed external service.
    pub fn resolve_file(&self, path: &Path) -> io::Result<PathBuf> {
        let path = self.resolve(path)?;
        if !fs::metadata(&path)?.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "expected a regular file",
            ));
        }
        Ok(path)
    }
}

/// Private journals are neither source files nor valid inputs for model tools.
pub fn is_private_state(path: &Path) -> bool {
    let mut parts = path.components();
    while let Some(part) = parts.next() {
        if part.as_os_str().eq_ignore_ascii_case(".agentor")
            && parts
                .clone()
                .next()
                .is_some_and(|next| next.as_os_str().eq_ignore_ascii_case("local"))
        {
            return true;
        }
    }
    false
}

#[cfg(windows)]
pub(crate) fn ordinary_windows_name(name: &std::ffi::OsStr) -> bool {
    let bytes = name.as_encoded_bytes();
    // Исключаем потоки NTFS и имена, которые Win32 нормализует перед открытием.
    if bytes.ends_with(b".")
        || bytes.ends_with(b" ")
        || bytes
            .iter()
            .any(|byte| b"<>:\"|?*".contains(byte) || *byte < 32)
    {
        return false;
    }
    // Имена устройств зарезервированы и с расширением (например, NUL.txt).
    let stem = bytes
        .split(|&byte| byte == b'.')
        .next()
        .unwrap_or(bytes)
        .trim_ascii_end();
    let stem = stem.to_ascii_uppercase();
    !matches!(
        stem.as_slice(),
        b"CON" | b"PRN" | b"AUX" | b"NUL" | b"CONIN$" | b"CONOUT$"
    ) && !stem
        .strip_prefix(b"COM")
        .or_else(|| stem.strip_prefix(b"LPT"))
        .is_some_and(|number| {
            matches!(
                number,
                [b'1'..=b'9'] | b"\xc2\xb9" | b"\xc2\xb2" | b"\xc2\xb3"
            )
        })
}

fn outside_workspace() -> io::Error {
    io::Error::new(
        io::ErrorKind::PermissionDenied,
        "path is outside the workspace",
    )
}
