use std::{
    collections::BTreeSet,
    io::{self, Read},
    path::{Component, Path, PathBuf},
};

use agentor_config::{Config, ConfigError, PromptFileError};
use cap_fs_ext::{DirExt, FollowSymlinks, OpenOptionsFollowExt, OpenOptionsSyncExt};
use cap_std::{ambient_authority, fs::Dir};
use pulldown_cmark::{Event, Parser, Tag, TagEnd};

const MAX_BYTES: u64 = 256 * 1024;
const MAX_IMPORT_DEPTH: usize = 5;
const MAX_IMPORTS: usize = 256;

#[cfg_attr(test, derive(Default))]
pub(crate) struct WorkspaceInstructions {
    root: PathBuf,
    home: Option<PathBuf>,
    agents: bool,
    claude: bool,
    entries: Vec<Entry>,
    seen: BTreeSet<PathBuf>,
    blocked_config: Option<PathBuf>,
    total: u64,
    imports: usize,
}

pub(super) struct Entry {
    pub(super) name: PathBuf,
    /// Relative to the instruction project root, independent of the file's location.
    pub(super) scope: Option<PathBuf>,
    pub(super) text: String,
    pub(super) claude: bool,
}

impl WorkspaceInstructions {
    pub(crate) fn load(
        config: &Config,
        root: &Path,
        directory: &Path,
        home: Option<&Path>,
        explicit_config: Option<&Path>,
    ) -> Result<Self, ConfigError> {
        let home = home.filter(|dir| dir.is_absolute()).map(Path::to_owned);
        let mut result = Self {
            root: root.to_owned(),
            home,
            agents: config.agents_md(),
            claude: config.claude_md(),
            entries: Vec::new(),
            seen: BTreeSet::new(),
            blocked_config: explicit_config.and_then(|path| path.canonicalize().ok()),
            total: 0,
            imports: 0,
        };
        if !result.enabled() {
            return Ok(result);
        }

        result.root = canonical(root)?;
        let directory = canonical(directory)?;
        let relative =
            directory
                .strip_prefix(&result.root)
                .map_err(|_| ConfigError::InvalidField {
                    path: directory.clone(),
                    field: if result.agents {
                        "AGENTS.md"
                    } else {
                        "CLAUDE.md"
                    }
                    .into(),
                    message: "directory outside workspace",
                })?;
        let mut directories = relative.ancestors().collect::<Vec<_>>();
        directories.reverse();
        let mut loader = Loader {
            blocked_config: result.blocked_config.as_deref(),
            ..Loader::default()
        };
        // Reserve discovered AGENTS.md paths before following any Claude imports of them.
        loader.entries = load_agents(result.agents, &result.root, &directories, &mut loader)?;
        if result.claude
            && let Some(home) = result.home.as_deref()
        {
            match home.canonicalize() {
                Ok(home) => {
                    loader.read_home(&home)?;
                }
                Err(error) if error.kind() == io::ErrorKind::NotFound => (),
                Err(error) => return Err(claude_error(home, home, error.into())),
            }
        }
        if result.claude {
            loader.project(&result.root, &directories)?;
        }
        result.entries = loader.finish();
        result.seen = loader.seen;
        result.total = loader.total;
        result.imports = loader.imports;
        Ok(result)
    }

    pub(crate) fn home(&self) -> Option<&Path> {
        self.home.as_deref()
    }

    pub(crate) fn enabled(&self) -> bool {
        self.agents || self.claude
    }

    pub(super) fn entries(&self) -> &[Entry] {
        &self.entries
    }

    pub(super) fn scoped(
        &self,
        workspace: &Path,
        directories: BTreeSet<PathBuf>,
        rebase: bool,
    ) -> Result<Vec<Entry>, ConfigError> {
        let prefix = if rebase {
            Path::new("")
        } else {
            let Ok(prefix) = workspace.strip_prefix(&self.root) else {
                return Ok(Vec::new());
            };
            prefix
        };
        let directories = directories
            .iter()
            .filter(|dir| {
                let scope = prefix.join(dir);
                !self
                    .entries
                    .iter()
                    .any(|entry| entry.scope.as_ref() == Some(&scope))
            })
            .map(PathBuf::as_path)
            .collect::<Vec<_>>();
        if directories.is_empty() {
            return Ok(Vec::new());
        }
        let rebase_path = |file: &Path| {
            if rebase
                && workspace != self.root
                && let Ok(relative) = file.strip_prefix(&self.root)
            {
                return workspace.join(relative);
            }
            file.to_owned()
        };
        // Coding workers keep startup text but look for scoped files in their checkout.
        let seen = self.seen.iter().map(|file| rebase_path(file)).collect();
        let blocked_config = self.blocked_config.as_deref().map(rebase_path);
        let mut loader = Loader {
            seen,
            blocked_config: blocked_config.as_deref(),
            total: self.total,
            imports: self.imports,
            ..Loader::default()
        };
        // Dynamic discovery cannot broaden the dispatcher's workspace boundary.
        loader.entries = load_agents(self.agents, workspace, &directories, &mut loader)?;
        if self.claude {
            loader.project(workspace, &directories)?;
        }
        let mut entries = loader.finish();
        if !prefix.as_os_str().is_empty() {
            for entry in &mut entries {
                entry.name = prefix.join(&entry.name);
                entry.scope = entry.scope.take().map(|scope| prefix.join(scope));
            }
        }
        Ok(entries)
    }
}

fn canonical(path: &Path) -> Result<PathBuf, ConfigError> {
    path.canonicalize().map_err(|source| ConfigError::Read {
        path: path.to_owned(),
        source,
    })
}

fn load_agents(
    enabled: bool,
    root: &Path,
    dirs: &[&Path],
    loader: &mut Loader<'_>,
) -> Result<Vec<Entry>, ConfigError> {
    if !enabled {
        return Ok(Vec::new());
    }
    let directories = dirs
        .iter()
        .filter(|dir| !loader.seen.contains(&root.join(dir.join("AGENTS.md"))));
    let loaded = agentor_config::read_project_instructions(root, directories, loader.total)?;
    Ok(loaded
        .into_iter()
        .map(|(name, text)| {
            loader.total += text.len() as u64;
            loader.seen.insert(root.join(&name));
            Entry {
                scope: name.parent().map(Path::to_owned),
                name,
                text,
                claude: false,
            }
        })
        .collect())
}

#[derive(Default)]
struct Loader<'a> {
    entries: Vec<Entry>,
    seen: BTreeSet<PathBuf>,
    blocked_config: Option<&'a Path>,
    total: u64,
    imports: usize,
}

impl Loader<'_> {
    fn read_home(&mut self, home: &Path) -> Result<(), ConfigError> {
        let dir = Dir::open_ambient_dir(home, ambient_authority())
            .map_err(|error| claude_error(home, home, error.into()))?;
        self.claude(home, &dir, Path::new(".claude/CLAUDE.md"), None, 0)
    }

    fn project(&mut self, root: &Path, directories: &[&Path]) -> Result<(), ConfigError> {
        let dir = Dir::open_ambient_dir(root, ambient_authority())
            .map_err(|error| claude_error(root, root, error.into()))?;
        for &scope in directories {
            for name in ["CLAUDE.md", ".claude/CLAUDE.md", "CLAUDE.local.md"] {
                self.claude(root, &dir, &scope.join(name), Some(scope), 0)?;
            }
        }
        Ok(())
    }

    fn claude(
        &mut self,
        root: &Path,
        dir: &Dir,
        file: &Path,
        scope: Option<&Path>,
        depth: usize,
    ) -> Result<(), ConfigError> {
        let absolute = root.join(file);
        if forbidden(file)
            || self.blocked_config.is_some_and(|config| absolute == config)
            || !self.seen.insert(absolute)
        {
            return Ok(());
        }
        let Some(text) = read_claude(dir, file, MAX_BYTES - self.total)
            .map_err(|error| claude_error(root, file, error))?
        else {
            return Ok(());
        };
        self.total += text.len() as u64;
        let imports = if depth < MAX_IMPORT_DEPTH {
            imports(&text)
                .take(MAX_IMPORTS.saturating_sub(self.imports))
                .filter_map(|token| {
                    self.imports += 1;
                    import_path(file, token, scope.is_none())
                })
                .collect::<Vec<_>>()
        } else {
            Vec::new()
        };
        if !text.trim().is_empty()
            && !self
                .entries
                .iter()
                .any(|entry| entry.scope.as_deref() == scope && entry.text.trim() == text.trim())
        {
            self.entries.push(Entry {
                name: scope.map_or_else(|| Path::new("~").join(file), |_| file.to_owned()),
                scope: scope.map(Path::to_owned),
                text,
                claude: true,
            });
        }
        for file in imports {
            self.claude(root, dir, &file, scope, depth + 1)?;
        }
        Ok(())
    }

    fn finish(&mut self) -> Vec<Entry> {
        // Stable sorting preserves AGENTS → CLAUDE → local order inside each scope.
        self.entries
            .sort_by(|left, right| left.scope.cmp(&right.scope));
        std::mem::take(&mut self.entries)
    }
}

fn claude_error(root: &Path, file: &Path, source: PromptFileError) -> ConfigError {
    ConfigError::PromptFile {
        path: root.to_owned(),
        field: "CLAUDE.md",
        file: root.join(file),
        source,
    }
}

fn read_claude(dir: &Dir, path: &Path, remaining: u64) -> Result<Option<String>, PromptFileError> {
    let mut dir = dir.try_clone()?;
    let mut parts = path.components().peekable();
    while let Some(Component::Normal(part)) = parts.next() {
        let metadata = match dir.symlink_metadata(part) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        if parts.peek().is_some() {
            if !metadata.is_dir() {
                return Ok(None);
            }
            dir = dir.open_dir_nofollow(part)?;
            continue;
        }
        if !metadata.is_file() {
            return Ok(None);
        }
        let mut options = cap_std::fs::OpenOptions::new();
        options.read(true).follow(FollowSymlinks::No).nonblock(true);
        let file = dir.open_with(part, &options)?;
        if !file.metadata()?.is_file() {
            return Err(PromptFileError::NotRegularFile);
        }
        let mut bytes = Vec::new();
        file.take(remaining + 1).read_to_end(&mut bytes)?;
        if bytes.len() as u64 > remaining {
            return Err(PromptFileError::TooLarge { limit: MAX_BYTES });
        }
        return String::from_utf8(bytes)
            .map(Some)
            .map_err(|_| PromptFileError::InvalidUtf8);
    }
    Ok(None)
}

fn forbidden(path: &Path) -> bool {
    agentor_tools::is_private_state(path)
        || [
            ".git",
            ".ssh",
            ".gnupg",
            ".aws",
            ".claude.json",
            ".credentials.json",
        ]
        .iter()
        .any(|name| {
            path.components()
                .any(|part| part.as_os_str().eq_ignore_ascii_case(name))
        })
        || path.ancestors().any(|parent| {
            [".config/agentor", ".agentor/config.local.toml"]
                .iter()
                .any(|suffix| parent.ends_with(suffix))
        })
        || path.file_name().is_some_and(|name| {
            let name = name.to_string_lossy();
            name.eq_ignore_ascii_case(".env")
                || name
                    .get(..5)
                    .is_some_and(|prefix| prefix.eq_ignore_ascii_case(".env."))
        })
}

fn import_path(file: &Path, token: &str, home: bool) -> Option<PathBuf> {
    if token.contains([':', '\\']) || token.chars().any(char::is_control) {
        return None;
    }
    let (mut path, relative) = match token.strip_prefix("~/") {
        Some(relative) if home => (PathBuf::new(), relative),
        Some(_) => return None,
        None => (file.parent()?.to_owned(), token),
    };
    for part in Path::new(relative).components() {
        match part {
            Component::Normal(part) => path.push(part),
            Component::CurDir => (),
            Component::ParentDir if path.pop() => (),
            _ => return None,
        }
    }
    (!path.as_os_str().is_empty()).then_some(path)
}

fn imports(text: &str) -> impl Iterator<Item = &str> {
    let mut code_block = false;
    Parser::new(text)
        .into_offset_iter()
        .filter_map(move |(event, offset)| match event {
            Event::Start(Tag::CodeBlock(_)) => {
                code_block = true;
                None
            }
            Event::End(TagEnd::CodeBlock) => {
                code_block = false;
                None
            }
            Event::Text(_) if !code_block => Some(&text[offset]),
            _ => None,
        })
        .flat_map(|prose| {
            prose.split_whitespace().filter_map(|token| {
                let path = token
                    .strip_prefix('@')?
                    .trim_end_matches([',', ';', '.', '!', '?', ')', ']']);
                (!path.is_empty()).then_some(path)
            })
        })
}

#[cfg(test)]
mod tests;
