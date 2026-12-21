use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use thiserror::Error;

use crate::oid::CommitOid;
use crate::path::{git_path, worktree_argument};
use crate::repository::{GitError, GitOperation, Repository};
use crate::worktree::WorktreeHead;

#[derive(Debug, Error)]
pub enum CheckWorktreeError {
    #[error("expected the absolute canonical worktree root: {path:?}")]
    InvalidDestination { path: PathBuf },
    #[error("cannot inspect {path:?} while checking the worktree: {source}")]
    InspectPath {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error("worktree destination is inside the source worktree: {path:?}")]
    InsideSource { path: PathBuf },
    #[error("destination is not a registered linked worktree of the source repository: {path:?}")]
    NotLinked { path: PathBuf },
    #[error("worktree destination does not have a detached HEAD: {path:?}")]
    NotDetached { path: PathBuf },
    #[error("worktree destination HEAD does not identify the exact commit {expected:?}: {path:?}")]
    CommitMismatch { path: PathBuf, expected: CommitOid },
    #[error(transparent)]
    Git(#[from] GitError),
}

impl Repository {
    /// Проверяет существующий канонический корень другого зарегистрированного
    /// linked worktree вне исходного дерева. HEAD должен быть detached и
    /// указывать на точный локальный коммит `commit`. Возвращает канонический
    /// путь (`Path::canonicalize`), принимает также его обычную форму Windows.
    ///
    /// Вызывающий код устанавливает доверие к репозиторию. Проверка читает
    /// метаданные и объекты Git без записи, checkout или запуска хуков; она
    /// не проверяет индекс и содержимое рабочих файлов. Чтения не атомарны:
    /// пути, регистрация и HEAD могут измениться во время или после проверки.
    /// Вызывающий код удерживает их стабильными вплоть до любой последующей записи.
    pub fn check_detached_worktree(
        &self,
        commit: &CommitOid,
        destination: impl AsRef<Path>,
    ) -> Result<PathBuf, CheckWorktreeError> {
        let (root, target, head) = self.linked_worktree(destination.as_ref())?;
        let WorktreeHead::Detached { commit: actual } = head else {
            return Err(CheckWorktreeError::NotDetached { path: root });
        };
        if actual.as_deref() != Some(commit.as_str())
            || !target.verify_exact_commit(commit, GitOperation::CheckWorktreeDestination)?
        {
            return Err(CheckWorktreeError::CommitMismatch {
                path: root,
                expected: commit.clone(),
            });
        }
        Ok(root)
    }

    /// Verify the on-disk identity and registration of a linked checkout.
    /// Unlike the creation check, this accepts branches and later HEAD changes.
    pub fn check_linked_worktree(
        &self,
        destination: impl AsRef<Path>,
    ) -> Result<PathBuf, CheckWorktreeError> {
        self.linked_worktree(destination.as_ref())
            .map(|(root, _, _)| root)
    }

    fn linked_worktree(
        &self,
        path: &Path,
    ) -> Result<(PathBuf, Self, WorktreeHead), CheckWorktreeError> {
        let invalid = || CheckWorktreeError::InvalidDestination { path: path.into() };
        if !path.is_absolute() {
            return Err(invalid());
        }
        let root = canonicalize(path)?;
        if root.starts_with(canonicalize(self.root())?) {
            return Err(CheckWorktreeError::InsideSource { path: root });
        }
        let argument = worktree_argument(&root).ok_or_else(invalid)?;
        if (path.as_os_str() != root.as_os_str() && !matches_argument(path, &argument))
            || !is_directory(&root)?
        {
            return Err(invalid());
        }

        let not_linked = || CheckWorktreeError::NotLinked { path: root.clone() };
        let worktrees = self.worktrees()?;
        // Git emits the main (possibly bare) entry before any linked worktrees.
        let mut matching = worktrees.iter().skip(1).filter(|entry| {
            entry
                .path
                .canonicalize()
                .is_ok_and(|registered| registered == root)
        });
        let entry = matching.next().ok_or_else(not_linked)?;
        if entry.prunable.is_some() || matching.next().is_some() {
            return Err(not_linked());
        }

        let Some(target) = Self::discover(argument)? else {
            return Err(not_linked());
        };
        if canonicalize(target.root())? != root {
            return Err(invalid());
        }
        let git_dir = canonicalize(target.git_dir())?;
        let common_dir = common_dir_of(self)?;
        // The destination's .git must point to its own registry entry, not
        // another worktree's metadata (even within the same repository).
        if git_dir == canonicalize(self.git_dir())?
            || common_dir != common_dir_of(&target)?
            || git_dir.parent() != Some(common_dir.join("worktrees").as_path())
            || !points_back(&git_dir, &root)?
        {
            return Err(not_linked());
        }

        Ok((root, target, entry.head.clone()))
    }
}

fn matches_argument(path: &Path, argument: &Path) -> bool {
    let path = path.as_os_str().as_encoded_bytes();
    let argument = argument.as_os_str().as_encoded_bytes();
    path.len() == argument.len()
        && path.iter().zip(argument).all(|(&actual, &expected)| {
            actual == expected || (cfg!(windows) && actual == b'/' && expected == b'\\')
        })
}

fn common_dir_of(repository: &Repository) -> Result<PathBuf, CheckWorktreeError> {
    let operation = GitOperation::CheckWorktreeDestination;
    let output = repository.read_bounded(
        repository.object_command().args([
            "rev-parse",
            "--path-format=absolute",
            "--git-common-dir",
        ]),
        operation,
        128 * 1024,
    )?;
    let path = output
        .strip_suffix(b"\n")
        .and_then(|bytes| git_path(bytes).ok())
        .filter(|path| path.is_absolute())
        .ok_or_else(|| {
            repository.invalid_output(operation, "expected an absolute common Git directory")
        })?;
    canonicalize(&path)
}

fn points_back(git_dir: &Path, root: &Path) -> Result<bool, CheckWorktreeError> {
    let backlink = git_dir.join("gitdir");
    let bytes = fs::read(&backlink).map_err(|source| inspect_path(&backlink, source))?;
    // Git stores an absolute path or one relative to the per-worktree Git dir.
    let Ok(path) = git_path(bytes.trim_ascii_end()) else {
        return Ok(false);
    };
    let path = git_dir.join(path);
    Ok(path.file_name() == Some(".git".as_ref())
        && path
            .parent()
            .is_some_and(|parent| parent.canonicalize().is_ok_and(|parent| parent == root)))
}

fn canonicalize(path: &Path) -> Result<PathBuf, CheckWorktreeError> {
    path.canonicalize()
        .map_err(|source| inspect_path(path, source))
}

fn is_directory(path: &Path) -> Result<bool, CheckWorktreeError> {
    path.metadata()
        .map(|metadata| metadata.is_dir())
        .map_err(|source| inspect_path(path, source))
}

fn inspect_path(path: &Path, source: io::Error) -> CheckWorktreeError {
    CheckWorktreeError::InspectPath {
        path: path.into(),
        source,
    }
}
