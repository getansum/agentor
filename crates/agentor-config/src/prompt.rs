use std::{
    collections::BTreeMap,
    fmt,
    fs::{self, File},
    io::Read,
    path::{Component, Path, PathBuf},
};

use crate::{ConfigError, PromptFileError};

pub(crate) const MAX_PROMPT_BYTES: u64 = 256 * 1024;

/// Individually replaceable parts of the two system prompt groups.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub enum PromptSection {
    Identity,
    Codebase,
    Validation,
    DestructiveActions,
    Autonomy,
    Clarification,
    Communication,
    FinalAnswer,
}

/// Текст инструкции из явно заданного UTF-8 файла размером до 256 КиБ.
pub enum PromptOverride {
    /// Замена всех встроенных системных инструкций (`prompts.system`).
    System(String),
    /// Замена встроенного раздела coding (`prompts.sections.coding`).
    Coding(String),
    /// Заменён interaction и, при наличии, coding.
    Sections {
        coding: Option<String>,
        interaction: String,
    },
    /// Individual replacements, optionally alongside a replacement of the other group.
    Custom {
        coding: Option<String>,
        interaction: Option<String>,
        parts: BTreeMap<PromptSection, String>,
    },
}

impl fmt::Debug for PromptOverride {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::System(_) => formatter.write_str("System(..)"),
            Self::Coding(_) => formatter.write_str("Coding(..)"),
            Self::Sections { .. } => formatter.write_str("Sections(..)"),
            Self::Custom { .. } => formatter.write_str("Custom(..)"),
        }
    }
}

pub(crate) struct Prompts {
    pub base: Option<PromptOverride>,
    pub files: Vec<String>,
    pub models: BTreeMap<String, String>,
    pub agents_md: bool,
    pub claude_md: bool,
}

impl fmt::Debug for Prompts {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Prompts")
            .field("base", &self.base)
            .finish_non_exhaustive()
    }
}

#[derive(Clone, Copy)]
pub(crate) struct ProjectPrompts<'a> {
    pub(crate) root: &'a Path,
    pub(crate) user_config: Option<&'a Path>,
}

pub(crate) fn load_text(
    path: &Path,
    field: &'static str,
    name: &str,
    project: Option<ProjectPrompts<'_>>,
) -> Result<String, ConfigError> {
    let relative = Path::new(name);
    // Отклоняем URL и пути с префиксом Windows независимо от платформы.
    if name.trim().is_empty()
        || name.chars().any(char::is_control)
        || name.contains(':')
        || name.starts_with('\\')
        || relative.has_root()
    {
        return Err(ConfigError::InvalidField {
            path: path.to_owned(),
            field: field.to_owned(),
            message: "expected a relative local file path",
        });
    }

    let file = path
        .parent()
        .unwrap_or_else(|| Path::new(""))
        .join(relative);
    let file_error = |source| ConfigError::PromptFile {
        path: path.to_owned(),
        field,
        file: file.clone(),
        source,
    };
    if let Some(project) = project.filter(|project| project.user_config != Some(path)) {
        let resolved = project.resolve(&file).map_err(file_error)?;
        read_text(&resolved).map_err(file_error)
    } else {
        read_text(&file).map_err(file_error)
    }
}

impl ProjectPrompts<'_> {
    fn resolve(self, file: &Path) -> Result<std::path::PathBuf, PromptFileError> {
        let resolved = file.canonicalize()?;
        if !resolved.starts_with(self.root.canonicalize()?)
            || self
                .user_config
                .is_some_and(|user| user.canonicalize().is_ok_and(|user| resolved == user))
        {
            return Err(PromptFileError::OutsideProject);
        }
        Ok(resolved)
    }
}

/// Reads regular AGENTS.md files along a canonical workspace path, outermost first.
/// Missing files are optional; links and unreadable files fail session setup.
pub fn project_instructions(
    root: &Path,
    directory: &Path,
) -> Result<Vec<(PathBuf, String)>, ConfigError> {
    let canonical = |path: &Path| {
        path.canonicalize().map_err(|source| ConfigError::Read {
            path: path.into(),
            source,
        })
    };
    let root = canonical(root)?;
    let directory = canonical(directory)?;
    let relative = directory
        .strip_prefix(&root)
        .map_err(|_| ConfigError::InvalidField {
            path: directory.clone(),
            field: "AGENTS.md".into(),
            message: "directory outside workspace",
        })?;
    read_project_instructions(
        &root,
        relative.ancestors().collect::<Vec<_>>().into_iter().rev(),
        0,
    )
}

/// Reads `AGENTS.md` in the given directories, in caller-supplied scope order.
/// The directories are canonical, workspace-relative paths provided by the host.
/// `already_loaded_bytes` counts startup instructions toward the same size limit.
pub fn read_project_instructions(
    root: &Path,
    directories: impl IntoIterator<Item = impl AsRef<Path>>,
    already_loaded_bytes: u64,
) -> Result<Vec<(PathBuf, String)>, ConfigError> {
    let mut result = Vec::new();
    let mut total = already_loaded_bytes;
    for dir in directories {
        let dir = dir.as_ref();
        let directory = root.join(dir);
        let invalid_directory = || ConfigError::InvalidField {
            path: directory.clone(),
            field: "AGENTS.md".into(),
            message: "expected a canonical directory inside the workspace",
        };
        if !dir
            .components()
            .all(|part| matches!(part, Component::Normal(_)))
        {
            return Err(invalid_directory());
        }
        match directory.canonicalize() {
            Ok(canonical) if canonical == directory => (),
            Ok(_) => return Err(invalid_directory()),
            Err(source) if source.kind() == std::io::ErrorKind::NotFound => continue,
            Err(source) => {
                return Err(ConfigError::Read {
                    path: directory,
                    source,
                });
            }
        }
        let name = dir.join("AGENTS.md");
        let file = root.join(&name);
        let error = |source| ConfigError::PromptFile {
            path: root.to_path_buf(),
            field: "AGENTS.md",
            file: file.clone(),
            source,
        };
        match fs::symlink_metadata(&file) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(error(e.into())),
            Ok(meta) if !meta.is_file() => return Err(error(PromptFileError::NotRegularFile)),
            Ok(_) => {}
        }
        let text = read_text(&file).map_err(error)?;
        total = total.saturating_add(text.len() as u64);
        if total > MAX_PROMPT_BYTES {
            return Err(error(PromptFileError::TooLarge {
                limit: MAX_PROMPT_BYTES,
            }));
        }
        if !text.trim().is_empty() {
            agentor_diagnostics::info!(event = "project_instructions_loaded", path = %file.display(), bytes = text.len());
            result.push((name, text));
        }
    }
    Ok(result)
}

fn read_text(path: &Path) -> Result<String, PromptFileError> {
    // Проверяем тип до открытия, чтобы не ждать подключения к именованному каналу.
    if !fs::metadata(path)?.is_file() {
        return Err(PromptFileError::NotRegularFile);
    }

    let mut bytes = Vec::new();
    File::open(path)?
        .take(MAX_PROMPT_BYTES + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_PROMPT_BYTES {
        return Err(PromptFileError::TooLarge {
            limit: MAX_PROMPT_BYTES,
        });
    }
    String::from_utf8(bytes).map_err(|_| PromptFileError::InvalidUtf8)
}
