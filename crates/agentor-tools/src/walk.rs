use std::fs::{self, FileType};
use std::io;
use std::path::{Path, PathBuf};

use globset::GlobMatcher;
use ignore::gitignore::{Gitignore, GitignoreBuilder};

use crate::workspace::Workspace;

/// Deterministic walk within a search directory, with ignore rules inherited from the workspace.
pub(crate) struct SearchWalk<'a> {
    workspace: &'a Workspace,
    scope: PathBuf,
    include: Option<GlobMatcher>,
    directories: Vec<Directory>,
    single: Option<PathBuf>,
}

impl<'a> SearchWalk<'a> {
    pub(crate) fn new(
        workspace: &'a Workspace,
        directory: &Path,
        include: Option<GlobMatcher>,
    ) -> io::Result<Self> {
        let scope = workspace.resolve(directory)?;
        if !fs::metadata(&scope)?.is_dir() {
            return Err(io::Error::new(
                io::ErrorKind::NotADirectory,
                "search directory",
            ));
        }
        Self::with_scope(workspace, scope, include)
    }

    pub(crate) fn file(workspace: &'a Workspace, path: &Path) -> io::Result<Self> {
        let scope = workspace.resolve(path)?;
        if fs::symlink_metadata(workspace.root().join(path))?
            .file_type()
            .is_symlink()
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "search does not follow file symlinks",
            ));
        }
        if !fs::metadata(&scope)?.is_file() {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "search file"));
        }
        if !scope.starts_with(workspace.root()) {
            return Ok(Self {
                workspace,
                single: Some(scope.clone()),
                scope,
                include: None,
                directories: Vec::new(),
            });
        }
        Self::with_scope(workspace, scope, None)
    }

    fn with_scope(
        workspace: &'a Workspace,
        scope: PathBuf,
        include: Option<GlobMatcher>,
    ) -> io::Result<Self> {
        let start = if scope.starts_with(workspace.root()) {
            workspace.root()
        } else {
            &scope
        };
        let directories = vec![Directory::open(workspace, start)?];
        Ok(Self {
            workspace,
            scope,
            include,
            directories,
            single: None,
        })
    }

    /// Yields workspace-relative regular file paths without traversing symlink entries.
    pub(crate) fn next_file(&mut self) -> io::Result<Option<PathBuf>> {
        if let Some(path) = self.single.take() {
            return Ok(Some(path));
        }
        while let Some(directory) = self.directories.last_mut() {
            let Some(entry) = directory.entries.next() else {
                self.directories.pop();
                continue;
            };
            let path = entry.path;
            if self.workspace.filtered(&path)
                || path
                    .file_name()
                    .is_some_and(|name| name.eq_ignore_ascii_case(".git"))
                || (self.workspace.hides_private_state()
                    && crate::workspace::is_private_state(&path))
                || !(path.starts_with(&self.scope) || self.scope.starts_with(&path))
            {
                continue;
            }
            let kind = entry.kind?;
            let ignored = self
                .directories
                .iter()
                .rev()
                .map(|directory| directory.rules.matched(&path, kind.is_dir()))
                .find(|rule| !rule.is_none())
                .is_some_and(|rule| rule.is_ignore());
            if ignored {
                continue;
            }
            if kind.is_dir() {
                self.directories
                    .push(Directory::open(self.workspace, &path)?);
            } else if kind.is_file()
                && self.include.as_ref().is_none_or(|glob| {
                    path.strip_prefix(&self.scope)
                        .is_ok_and(|scoped| glob.is_match(scoped))
                })
            {
                return Ok(Some(self.workspace.relative(&path)?.to_path_buf()));
            }
        }
        Ok(None)
    }
}

struct Directory {
    entries: std::vec::IntoIter<Entry>,
    rules: Gitignore,
}

struct Entry {
    path: PathBuf,
    kind: io::Result<FileType>,
}

impl Directory {
    fn open(workspace: &Workspace, path: &Path) -> io::Result<Self> {
        let path = workspace.resolve(path)?;
        let mut rules = GitignoreBuilder::new(&path);
        let ignore_path = path.join(".gitignore");
        match fs::symlink_metadata(&ignore_path) {
            Ok(metadata) if metadata.is_file() && !workspace.filtered(&ignore_path) => {
                if let Some(error) = rules.add(workspace.resolve(&ignore_path)?) {
                    return Err(io::Error::other(error));
                }
            }
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        let rules = rules.build().map_err(io::Error::other)?;
        // On Unix, DirEntry keeps the open directory alive even after ReadDir
        // is dropped. Keep only owned data in the DFS stack. Defer file type
        // errors until the entry survives the path filters in next_file.
        let mut entries = fs::read_dir(path)?
            .map(|entry| {
                let entry = entry?;
                Ok(Entry {
                    path: entry.path(),
                    kind: entry.file_type(),
                })
            })
            .collect::<io::Result<Vec<_>>>()?;
        entries.sort_by(|a, b| a.path.file_name().cmp(&b.path.file_name()));
        Ok(Self {
            entries: entries.into_iter(),
            rules,
        })
    }
}
