use std::fmt;
use std::fs::{self, File};
use std::io::{self, BufReader};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use agentor_hooks::{Event, EventOrigin, HookRegistry, ProjectPath, RestrictionDecision};

use crate::MutationError;

mod wildcard;

/// Корень для чтения, поиска и правки. Пути могут быть абсолютными или относительными к корню.
/// По умолчанию цели за пределами корня запрещены; файловые инструменты могут расширить область.
/// Проверка путей не заменяет изоляцию файловой системы при конкурентном изменении ссылок.
#[derive(Clone)]
pub struct Workspace {
    root: PathBuf,
    write_hooks: Option<Arc<HookRegistry>>,
    file_tools: Option<FileToolPaths>,
}

#[derive(Clone)]
struct FileToolPaths {
    /// What a leading `~` stands for.
    home: Option<PathBuf>,
    temp: Vec<PathBuf>,
    approved: Vec<(PathBuf, bool)>,
    filter: Option<Arc<PathFilter>>,
    /// Whether `*` in a path stands for the only existing match.
    wildcards: bool,
}

type PathFilter = dyn Fn(&Path) -> bool + Send + Sync;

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
            file_tools: None,
        })
    }

    /// Creates a scope for ordinary file tools without changing internal project consumers.
    /// In this scope a leading `~` is the user's home, as in a shell; `./~` is a literal name.
    pub fn for_file_tools(&self) -> Self {
        let mut workspace = self.clone();
        let candidates = [std::env::temp_dir()];
        #[cfg(unix)]
        let candidates = candidates
            .into_iter()
            .chain(["/tmp".into(), "/var/tmp".into()]);
        let temp = candidates
            .into_iter()
            .filter(|path| path.is_absolute())
            .filter_map(|path| path.canonicalize().ok())
            .filter(|path| path.parent().is_some() && path.is_dir())
            .collect();
        workspace.file_tools = Some(FileToolPaths {
            home: std::env::home_dir().filter(|path| path.is_absolute()),
            temp,
            approved: Vec::new(),
            filter: None,
            wildcards: false,
        });
        workspace
    }

    /// Lets paths of read-only file tools use `*` for a part of one component. Each path
    /// must have exactly one existing match. Never combined with tools that write.
    pub fn with_path_wildcards(mut self) -> Self {
        if let Some(scope) = &mut self.file_tools {
            scope.wildcards = true;
        }
        self
    }

    /// The real name behind a path with `*`, relative to the root when it is inside.
    /// `None` if the path means itself in this scope.
    pub(crate) fn wildcard_target(&self, path: &Path) -> io::Result<Option<PathBuf>> {
        if !wildcard::is_pattern(path)
            || !self
                .file_tools
                .as_ref()
                .is_some_and(|scope| scope.wildcards)
        {
            return Ok(None);
        }
        let target = self.absolute(path)?;
        Ok(Some(match target.strip_prefix(&self.root) {
            Ok(relative) if !relative.as_os_str().is_empty() => relative.to_path_buf(),
            _ => target,
        }))
    }

    /// Extends this invocation's scope with the canonical paths approved by the operator.
    pub fn with_approved_paths(mut self, paths: Vec<PathBuf>) -> Self {
        if let Some(scope) = &mut self.file_tools {
            scope.approved = paths
                .into_iter()
                .map(|path| {
                    let directory = fs::symlink_metadata(&path).is_ok_and(|metadata| {
                        metadata.is_dir() && !crate::snapshot_publication::is_link(&metadata)
                    });
                    (path, directory)
                })
                .collect();
        }
        self
    }

    /// Further restrict this invocation, including entries encountered during traversal.
    pub fn with_path_filter(
        mut self,
        filter: impl Fn(&Path) -> bool + Send + Sync + 'static,
    ) -> Self {
        if let Some(scope) = &mut self.file_tools {
            let previous = scope.filter.take();
            scope.filter = Some(Arc::new(move |path| {
                previous.as_ref().is_none_or(|permit| permit(path)) && filter(path)
            }));
        }
        self
    }

    pub(crate) fn filtered(&self, path: &Path) -> bool {
        self.file_tools
            .as_ref()
            .and_then(|scope| scope.filter.as_ref())
            .is_some_and(|permit| !permit(path))
    }

    /// Identifies a requested target for approval, including paths not created yet.
    pub fn file_tool_path(&self, path: &Path) -> io::Result<PathBuf> {
        let absolute = self.absolute(path)?;
        match absolute.canonicalize() {
            result @ Ok(_) => return result,
            Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
            Err(_) => (),
        }
        let mut suffix = Vec::new();
        let mut prefix = absolute.as_path();
        loop {
            match fs::symlink_metadata(prefix) {
                Ok(_) => {
                    let mut canonical = prefix.canonicalize()?;
                    if !suffix.is_empty() && !canonical.is_dir() {
                        return Err(io::Error::new(
                            io::ErrorKind::NotADirectory,
                            "path ancestor",
                        ));
                    }
                    canonical.extend(suffix.into_iter().rev());
                    return Ok(canonical);
                }
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    let Some((parent, name)) = prefix.parent().zip(prefix.file_name()) else {
                        return Err(error);
                    };
                    if fs::symlink_metadata(parent.join(name)).is_ok() {
                        return Err(error);
                    }
                    suffix.push(name);
                    prefix = parent;
                }
                Err(error) => return Err(error),
            }
        }
    }

    /// Checks an already canonical target against this scope without following links.
    pub fn allows_file_tool_path(&self, canonical: &Path) -> bool {
        self.relative(canonical).is_ok()
    }

    pub(crate) fn hides_private_state(&self) -> bool {
        self.file_tools.is_none()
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
        let Some(registry) = self
            .write_hooks
            .as_ref()
            .filter(|_| !relative.is_absolute())
        else {
            return Ok(());
        };
        let path = ProjectPath::new(relative)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error))?;
        let event = Event::BeforeWrite(path);
        let origin = EventOrigin::default();
        match registry.evaluate(&event, &origin).decision {
            RestrictionDecision::NoObjection => Ok(()),
            RestrictionDecision::Denied(restrictions) => {
                agentor_diagnostics::warn!(event = "write_hook_denied", path = %relative.display(), restrictions = restrictions.len());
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

    /// Resolves an existing path within this workspace's authorized scope.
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
        let parent = if self.file_tools.is_some() {
            parent.canonicalize()?
        } else {
            self.resolve(&parent)?
        };
        if !fs::metadata(&parent)?.is_dir() {
            return Err(io::Error::new(io::ErrorKind::NotADirectory, "file parent"));
        }
        let target = parent.join(name);
        if self.file_tools.is_some() {
            self.relative(&self.file_tool_path(&target)?)?;
            self.relative(&target)?;
        }
        Ok(target)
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
        let absolute = self.lexically_absolute(path)?;
        if wildcard::is_pattern(path)
            && self
                .file_tools
                .as_ref()
                .is_some_and(|scope| scope.wildcards)
        {
            return wildcard::expand(&absolute, &self.root);
        }
        Ok(absolute)
    }

    fn lexically_absolute(&self, path: &Path) -> io::Result<PathBuf> {
        if let Some(scope) = &self.file_tools
            && let Ok(rest) = path.strip_prefix("~")
        {
            let home = scope.home.as_ref().ok_or_else(|| {
                io::Error::new(io::ErrorKind::NotFound, "home directory is unknown")
            })?;
            return Ok(home.join(rest));
        }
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
        if self.filtered(path) {
            return Err(outside_workspace());
        }
        let relative = match path.strip_prefix(&self.root) {
            Ok(relative) => relative,
            Err(_)
                if path.is_absolute()
                    && self.file_tools.as_ref().is_some_and(|scope| {
                        scope.temp.iter().any(|root| path.starts_with(root))
                            || scope.approved.iter().any(|(target, directory)| {
                                path == target || (*directory && path.starts_with(target))
                            })
                    }) =>
            {
                return Ok(path);
            }
            Err(_) => return Err(outside_workspace()),
        };
        if self.hides_private_state() && is_private_state(relative) {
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

/// Identifies local journals and runtime state for project indexing and publication filters.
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_wildcard_path_stands_for_its_only_match_in_reading_tools() {
        let temp = tempfile::tempdir().unwrap();
        let base = temp.path().canonicalize().unwrap();
        let (root, registry) = (base.join("project"), base.join("registry"));
        fs::create_dir_all(root.join("src")).unwrap();
        for path in [
            "io-1a/ui-1.0/src",
            "io-1a/ui_render-1.0/src",
            "git-2b",
            ".cache",
        ] {
            fs::create_dir_all(registry.join(path)).unwrap();
        }
        let source = registry.join("io-1a/ui-1.0/src/lib.rs");
        fs::write(&source, "").unwrap();
        for name in ["a.rs", "b.rs", "[id].ts"] {
            fs::write(root.join("src").join(name), "").unwrap();
        }
        let mut writing = Workspace::new(&root).unwrap().for_file_tools();
        writing.file_tools.as_mut().unwrap().temp.clear();
        let reading = writing.clone().with_path_wildcards();

        // Approval sees the real name; the pattern alone grants nothing.
        let path = registry.join("*/ui-1*/src/lib.rs");
        assert_eq!(reading.file_tool_path(&path).unwrap(), source);
        assert!(reading.resolve(&path).is_err());
        let approved = reading.clone().with_approved_paths(vec![source.clone()]);
        assert_eq!(approved.resolve(&path).unwrap(), source);
        // A match that appears after the approval is not covered by it.
        fs::create_dir_all(registry.join("io-0/ui-1.1/src")).unwrap();
        fs::write(registry.join("io-0/ui-1.1/src/lib.rs"), "").unwrap();
        assert!(approved.resolve(&path).is_err());

        let error = |path: &Path| reading.file_tool_path(path).unwrap_err();
        // Names outside the workspace are not revealed before approval.
        let outside = error(&registry.join("*"));
        assert_eq!(outside.kind(), io::ErrorKind::InvalidInput);
        assert!(outside.to_string().contains("3 entries;"), "{outside}");
        let inside = error(Path::new("src/*.rs")).to_string();
        assert!(
            inside.contains("src/a.rs") || inside.contains("src\\a.rs"),
            "{inside}"
        );
        assert_eq!(error(Path::new("src/*.py")).kind(), io::ErrorKind::NotFound);
        assert_eq!(
            error(Path::new("src/**")).kind(),
            io::ErrorKind::InvalidInput
        );
        assert_eq!(
            reading
                .wildcard_target(Path::new("s*/[id]*"))
                .unwrap()
                .unwrap(),
            Path::new("src/[id].ts")
        );
        assert_eq!(
            reading.wildcard_target(Path::new("src/a.rs")).unwrap(),
            None
        );

        // Only reading tools expand the star. Windows rejects it in a literal name.
        let path = Path::new("src/a*");
        assert_eq!(reading.resolve(path).unwrap(), root.join("src/a.rs"));
        assert_eq!(writing.wildcard_target(path).unwrap(), None);
        #[cfg(not(windows))]
        assert_eq!(writing.file_tool_path(path).unwrap(), root.join(path));
        #[cfg(windows)]
        assert!(writing.file_tool_path(path).is_err());
    }

    #[test]
    fn file_tools_expand_the_home_directory_without_widening_the_scope() {
        let temp = tempfile::tempdir().unwrap();
        let base = temp.path().canonicalize().unwrap();
        let (root, home) = (base.join("project"), base.join("home"));
        fs::create_dir_all(&root).unwrap();
        fs::create_dir(&home).unwrap();
        fs::write(home.join("source.rs"), "").unwrap();

        let internal = Workspace::new(&root).unwrap();
        let mut workspace = internal.for_file_tools();
        let scope = workspace.file_tools.as_mut().unwrap();
        scope.home = Some(home.clone());
        scope.temp.clear();

        let path = Path::new("~/source.rs");
        let target = home.join("source.rs");
        assert_eq!(workspace.file_tool_path(path).unwrap(), target);
        assert_eq!(workspace.file_tool_path(Path::new("~")).unwrap(), home);
        assert_eq!(
            workspace.resolve(path).unwrap_err().kind(),
            outside_workspace().kind()
        );
        let approved = workspace.clone().with_approved_paths(vec![target.clone()]);
        assert_eq!(approved.resolve(path).unwrap(), target);

        // Only a whole leading component is the home; internal consumers never expand it.
        for literal in ["./~/source.rs", "~other/source.rs"] {
            assert_eq!(
                workspace.file_tool_path(Path::new(literal)).unwrap(),
                root.join(literal.trim_start_matches("./"))
            );
        }
        assert_eq!(
            internal.resolve(path).unwrap_err().kind(),
            io::ErrorKind::NotFound
        );

        workspace.file_tools.as_mut().unwrap().home = None;
        assert_eq!(
            workspace.file_tool_path(path).unwrap_err().kind(),
            io::ErrorKind::NotFound
        );
    }
}
