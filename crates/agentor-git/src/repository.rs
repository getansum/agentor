use std::fmt;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Output, Stdio};

use agentor_process::CancellationToken;
use thiserror::Error;

use crate::oid::{CommitOid, CommitPrefix};
use crate::path::{git_path, worktree_argument};
use crate::status::RepositoryStatus;
use crate::worktree::Worktree;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GitOperation {
    Discover,
    Status,
    ListFiles,
    Diff,
    Log,
    Show,
    ListWorktrees,
    VerifyFileCommit,
    FindCommitFile,
    ReadCommitBlob,
    VerifyWorktreeCommit,
    CheckWorktreeDestination,
    AddDetachedWorktree,
    RemoveDetachedWorktree,
}

impl fmt::Display for GitOperation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Discover => "discover repository",
            Self::Status => "read status",
            Self::ListFiles => "list project files",
            Self::Diff => "read diff",
            Self::Log => "read commit log",
            Self::Show => "show commit",
            Self::ListWorktrees => "list worktrees",
            Self::VerifyFileCommit => "verify the file's commit",
            Self::FindCommitFile => "find the file in the commit tree",
            Self::ReadCommitBlob => "read the committed blob",
            Self::VerifyWorktreeCommit => "verify the worktree commit",
            Self::CheckWorktreeDestination => "check the worktree destination",
            Self::AddDetachedWorktree => "add a detached worktree",
            Self::RemoveDetachedWorktree => "remove a detached worktree",
        })
    }
}

#[derive(Debug, Error)]
pub enum GitError {
    #[error("cannot run Git to {operation} in {directory:?}: {source}")]
    Run {
        operation: GitOperation,
        directory: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error("Git failed to {operation} in {directory:?} ({exit_status}): {stderr}")]
    Failed {
        operation: GitOperation,
        directory: PathBuf,
        exit_status: ExitStatus,
        stderr: String,
    },
    #[error("the Git repository at {directory:?} has no working tree at the given location")]
    NoWorkTree { directory: PathBuf },
    #[error("invalid Git output while attempting to {operation} in {directory:?}: {reason}")]
    InvalidOutput {
        operation: GitOperation,
        directory: PathBuf,
        reason: &'static str,
    },
}

#[derive(Debug, Error)]
pub enum AddWorktreeError {
    #[error("expected an absolute worktree destination with a file name usable by Git: {path:?}")]
    InvalidDestination { path: PathBuf },
    #[error("cannot inspect {path:?} while preparing the worktree: {source}")]
    InspectPath {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error("worktree destination is inside the source worktree: {path:?}")]
    InsideSource { path: PathBuf },
    #[error("worktree destination already exists: {path:?}")]
    DestinationExists { path: PathBuf },
    #[error("{oid:?} does not resolve to a commit with that exact object ID")]
    CommitMismatch { oid: CommitOid },
    #[error(transparent)]
    Git(#[from] GitError),
}

/// Локальное рабочее дерево Git. Хранит пути, обнаруженные Git, и не держит
/// индекс открытым. Каждое чтение статуса запускает отдельный процесс.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Repository {
    root: PathBuf,
    git_dir: PathBuf,
}

/// A single bounded Git text query.
pub enum GitRead {
    Status,
    Diff { staged: bool },
    Log { count: u32 },
    Show(CommitPrefix),
    Worktrees,
}

impl Repository {
    /// Returns bounded `git status --short` output for a trusted caller. A wholly
    /// untracked directory is one line; [`Self::status`] lists its files.
    pub fn status_text(&self, max_bytes: usize) -> Result<Vec<u8>, GitError> {
        self.read_text(GitRead::Status, max_bytes, &CancellationToken::new())
    }

    pub fn diff_text(&self, staged: bool, max_bytes: usize) -> Result<Vec<u8>, GitError> {
        self.read_text(
            GitRead::Diff { staged },
            max_bytes,
            &CancellationToken::new(),
        )
    }

    pub fn log_text(&self, count: u32, max_bytes: usize) -> Result<Vec<u8>, GitError> {
        self.read_text(GitRead::Log { count }, max_bytes, &CancellationToken::new())
    }

    pub fn show_text(&self, commit: &CommitPrefix, max_bytes: usize) -> Result<Vec<u8>, GitError> {
        self.read_text(
            GitRead::Show(commit.clone()),
            max_bytes,
            &CancellationToken::new(),
        )
    }

    pub fn worktrees_text(&self, max_bytes: usize) -> Result<Vec<u8>, GitError> {
        self.read_text(GitRead::Worktrees, max_bytes, &CancellationToken::new())
    }

    /// Stops Git and its process group/job on overflow or cancellation. Cancellation
    /// is reported as `GitError::Run` with `io::ErrorKind::Interrupted`.
    pub fn read_text(
        &self,
        query: GitRead,
        max_bytes: usize,
        cancellation: &CancellationToken,
    ) -> Result<Vec<u8>, GitError> {
        let (mut command, operation) = self.text_command(query, &[], false);
        let output = run_bounded(&mut command, operation, &self.root, max_bytes, cancellation)?;
        checked_stdout(output, operation, &self.root)
    }

    /// Reruns a Git text query and retains only the requested stdout window.
    /// The boolean indicates whether more stdout followed; the command must succeed.
    /// Paths apply to diff/show, and summary selects the stat view for diff.
    pub fn read_text_window(
        &self,
        query: GitRead,
        paths: &[crate::RepositoryPath],
        summary: bool,
        offset: u64,
        max_bytes: usize,
        cancellation: &CancellationToken,
    ) -> Result<(Vec<u8>, bool), GitError> {
        let (command, operation) = self.text_command(query, paths, summary);
        let started = std::time::Instant::now();
        agentor_diagnostics::info!(event = "git_started", ?operation, directory = %self.root.display(), limit_bytes = max_bytes, offset);
        let (output, more) = agentor_process::windowed_output(command, offset, max_bytes, 8192, cancellation)
            .inspect_err(|error| agentor_diagnostics::warn!(event = "git_failed", ?operation, kind = ?error.kind()))
            .map_err(|source| GitError::Run { operation, directory: self.root.clone(), source })?;
        agentor_diagnostics::info!(event = "git_finished", ?operation, status = ?output.status, elapsed_ms = started.elapsed().as_millis() as u64, stdout_bytes = output.stdout.len(), stderr_bytes = output.stderr.len(), more);
        Ok((checked_stdout(output, operation, &self.root)?, more))
    }

    fn text_command(
        &self,
        query: GitRead,
        paths: &[crate::RepositoryPath],
        summary: bool,
    ) -> (Command, GitOperation) {
        let mut command = self.command();
        if !paths.is_empty() {
            command.arg("--literal-pathspecs");
        }
        let operation = match query {
            GitRead::Status => {
                command.args([
                    "-c",
                    "core.fsmonitor=false",
                    "status",
                    "--porcelain=v1",
                    "--branch",
                    "--untracked-files=normal",
                ]);
                GitOperation::Status
            }
            GitRead::Diff { staged } => {
                command.args([
                    "-c",
                    "core.fsmonitor=false",
                    "diff",
                    "--no-ext-diff",
                    "--no-textconv",
                    "--no-color",
                ]);
                if staged {
                    command.arg("--cached");
                }
                if summary {
                    command.arg("--stat");
                }
                command
                    .arg("--")
                    .args(paths.iter().map(|path| path.as_os_str()));
                GitOperation::Diff
            }
            GitRead::Log { count } => {
                command.args([
                    "--no-replace-objects",
                    "log",
                    "--format=%h %as %s",
                    "--no-color",
                    "--max-count",
                    &count.to_string(),
                    "HEAD",
                    "--",
                ]);
                GitOperation::Log
            }
            GitRead::Show(commit) => {
                command.args([
                    "--no-replace-objects",
                    "show",
                    "--no-ext-diff",
                    "--no-textconv",
                    "--no-color",
                    "--format=fuller",
                    commit.as_str(),
                    "--",
                ]);
                command.args(paths.iter().map(|path| path.as_os_str()));
                GitOperation::Show
            }
            GitRead::Worktrees => {
                command.args(["worktree", "list", "--porcelain"]);
                GitOperation::ListWorktrees
            }
        };
        (command, operation)
    }

    /// Ищет рабочее дерево из существующего каталога, в том числе из его
    /// подкаталога или связанного worktree. Возвращает `Ok(None)` только вне
    /// репозитория; bare-репозиторий и каталог метаданных дают `NoWorkTree`.
    pub fn discover(directory: impl AsRef<Path>) -> Result<Option<Self>, GitError> {
        Self::discover_with_cancellation(directory, &CancellationToken::new())
    }

    /// Like [`Self::discover`], with cancellation covering both Git invocations.
    pub fn discover_with_cancellation(
        directory: impl AsRef<Path>,
        cancellation: &CancellationToken,
    ) -> Result<Option<Self>, GitError> {
        let directory = directory.as_ref();
        let operation = GitOperation::Discover;
        let mut git = command(directory);
        let output = run_bounded(
            git.args(["rev-parse", "--show-toplevel"]),
            operation,
            directory,
            128 * 1024,
            cancellation,
        )?;
        if !output.status.success() {
            if output.stderr.starts_with(b"fatal: not a git repository (") {
                return Ok(None);
            }
            if output
                .stderr
                .starts_with(b"fatal: this operation must be run in a work tree")
            {
                return Err(GitError::NoWorkTree {
                    directory: directory.into(),
                });
            }
            return Err(failed(output, operation, directory));
        }
        let root = discovery_path(&output.stdout, directory)?;

        let output = run_bounded(
            command(&root).args(["rev-parse", "--absolute-git-dir"]),
            operation,
            &root,
            128 * 1024,
            cancellation,
        )?;
        if !output.status.success() {
            return Err(failed(output, operation, &root));
        }
        let git_dir = discovery_path(&output.stdout, &root)?;
        Ok(Some(Self { root, git_dir }))
    }

    /// Абсолютный путь к корню рабочего дерева.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Абсолютный путь к каталогу метаданных именно этого рабочего дерева.
    pub fn git_dir(&self) -> &Path {
        &self.git_dir
    }

    /// Читает текущий статус без опциональной записи индекса. Возвращает все
    /// неигнорируемые неотслеживаемые файлы. Git может вызывать настроенные
    /// clean-фильтры; вызывающий код определяет доверие к репозиторию.
    pub fn status(&self) -> Result<RepositoryStatus, GitError> {
        let operation = GitOperation::Status;
        let output = run(
            self.command().args([
                "-c",
                "core.fsmonitor=false",
                "status",
                "--porcelain=v2",
                "-z",
                "--untracked-files=all",
                "--ignore-submodules=none",
                "--renames",
            ]),
            operation,
            &self.root,
        )?;
        if !output.status.success() {
            return Err(failed(output, operation, &self.root));
        }
        RepositoryStatus::parse(&output.stdout).map_err(|reason| GitError::InvalidOutput {
            operation,
            directory: self.root.clone(),
            reason,
        })
    }

    /// Index entries under literal project paths. Untracked files come from status.
    /// Index entries may be missing on disk (unstaged deletions).
    pub fn tracked_files_under(
        &self,
        paths: &[crate::RepositoryPath],
    ) -> Result<Vec<PathBuf>, GitError> {
        if paths.is_empty() {
            return Ok(Vec::new());
        }
        let operation = GitOperation::ListFiles;
        let output = run(
            self.command()
                .args([
                    "-c",
                    "core.fsmonitor=false",
                    "--literal-pathspecs",
                    "ls-files",
                    "--cached",
                    "-z",
                    "--",
                ])
                .args(paths.iter().map(|p| p.as_os_str())),
            operation,
            &self.root,
        )?;
        if !output.status.success() {
            return Err(failed(output, operation, &self.root));
        }
        output
            .stdout
            .split(|b| *b == 0)
            .filter(|part| !part.is_empty())
            .map(|part| {
                git_path(part).map_err(|reason| GitError::InvalidOutput {
                    operation,
                    directory: self.root.clone(),
                    reason,
                })
            })
            .collect()
    }

    /// Читает список рабочих деревьев в порядке Git, включая основную запись
    /// (в том числе bare) и зарегистрированные деревья с отсутствующими путями.
    /// Запускает отдельный процесс Git и не меняет метаданные рабочих деревьев.
    pub fn worktrees(&self) -> Result<Vec<Worktree>, GitError> {
        let operation = GitOperation::ListWorktrees;
        let output = run(
            self.command()
                .args(["worktree", "list", "--porcelain", "-z"]),
            operation,
            &self.root,
        )?;
        if !output.status.success() {
            return Err(failed(output, operation, &self.root));
        }
        Worktree::parse_list(&output.stdout).map_err(|reason| GitError::InvalidOutput {
            operation,
            directory: self.root.clone(),
            reason,
        })
    }

    /// Создаёт связанное рабочее дерево в detached HEAD ровно на `commit`.
    /// Возвращает абсолютный путь с каноническим родителем. Git извлекает
    /// только содержимое коммита, используя отдельный индекс нового дерева.
    ///
    /// Вызывающий код отвечает за доверие и подтверждение операции. Хуки
    /// Git отключены для этой команды; checkout может вызывать фильтры.
    /// Родитель должен существовать, а сам путь — отсутствовать и находиться
    /// вне исходного рабочего дерева. Проверка путей не атомарна с запуском
    /// Git: при гонке Git проверяет назначение по своим правилам (например,
    /// допускает пустой каталог). Вызывающий код контролирует назначения и
    /// их родителей до завершения операции. Agentor не удаляет остатки при
    /// сбое; Git может выполнить собственную очистку.
    pub fn add_detached_worktree(
        &self,
        commit: &CommitOid,
        destination: impl AsRef<Path>,
    ) -> Result<PathBuf, AddWorktreeError> {
        if !self.verify_exact_commit(commit, GitOperation::VerifyWorktreeCommit)? {
            return Err(AddWorktreeError::CommitMismatch {
                oid: commit.clone(),
            });
        }

        let destination = self.new_worktree_destination(destination.as_ref())?;
        let argument = worktree_argument(&destination).ok_or_else(|| {
            AddWorktreeError::InvalidDestination {
                path: destination.clone(),
            }
        })?;
        let operation = GitOperation::AddDetachedWorktree;
        let output = run(
            self.command()
                .args([
                    "--no-replace-objects",
                    "-c",
                    "core.hooksPath=/dev/null",
                    "-c",
                    "core.fsmonitor=false",
                    "worktree",
                    "add",
                    "--detach",
                    "--",
                ])
                .arg(&argument)
                .arg(commit.as_str()),
            operation,
            &self.root,
        )?;
        if !output.status.success() {
            return Err(failed(output, operation, &self.root).into());
        }
        Ok(argument)
    }

    /// Verify that a linked checkout is unchanged and has no ignored content.
    /// Accepts the same destination spellings as [`Self::check_detached_worktree`].
    pub fn check_clean_detached(
        &self,
        commit: &CommitOid,
        destination: &Path,
        expected_git_dir: &Path,
    ) -> Result<(), Box<dyn std::error::Error>> {
        self.clean_detached_argument(commit, destination, expected_git_dir)
            .map(drop)
    }

    fn clean_detached_argument(
        &self,
        commit: &CommitOid,
        destination: &Path,
        expected_git_dir: &Path,
    ) -> Result<PathBuf, Box<dyn std::error::Error>> {
        let checked = self.check_detached_worktree(commit, destination)?;
        if self.root.canonicalize()?.starts_with(&checked) {
            return Err(io::Error::other("worktree contains the source worktree").into());
        }
        // Validate identity using canonical paths, but pass Git the ordinary Windows path.
        let argument =
            worktree_argument(&checked).ok_or_else(|| io::Error::other("invalid worktree path"))?;
        let target =
            Self::discover(&argument)?.ok_or_else(|| io::Error::other("missing worktree"))?;
        if target.git_dir() != expected_git_dir {
            return Err(io::Error::other("worktree Git directory changed").into());
        }
        if target.git_dir().join("locked").try_exists()? {
            return Err(io::Error::other("worktree is locked").into());
        }
        if !target.status()?.is_clean() {
            return Err(io::Error::other("worktree has tracked or untracked changes").into());
        }
        let operation = GitOperation::RemoveDetachedWorktree;
        let index = run(
            target.command().args(["ls-files", "-v", "-z"]),
            operation,
            &checked,
        )?;
        if !index.status.success() {
            return Err(failed(index, operation, &checked).into());
        }
        if index
            .stdout
            .split(|byte| *byte == 0)
            .filter(|entry| !entry.is_empty())
            .any(|entry| !entry.starts_with(b"H "))
        {
            return Err(io::Error::other("worktree index contains entries Git may skip").into());
        }
        // Without exclude rules, ls-files reports ignored files as well.
        let output = run(
            target
                .command()
                .args(["ls-files", "--others", "--directory", "-z"]),
            operation,
            &checked,
        )?;
        if !output.status.success() {
            return Err(failed(output, operation, &checked).into());
        }
        if !output.stdout.is_empty() {
            return Err(io::Error::other("worktree contains untracked or ignored content").into());
        }
        Ok(argument)
    }

    /// Removes a verified clean linked checkout without force. The caller owns
    /// the checkout and must exclude external writers for the entire operation.
    pub fn remove_clean_detached(
        &self,
        commit: &CommitOid,
        destination: &Path,
        expected_git_dir: &Path,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let argument = self.clean_detached_argument(commit, destination, expected_git_dir)?;
        let operation = GitOperation::RemoveDetachedWorktree;
        let output = run(
            self.command()
                .args(["-c", "core.fsmonitor=false", "worktree", "remove", "--"])
                .arg(argument),
            operation,
            &self.root,
        )?;
        if !output.status.success() {
            return Err(failed(output, operation, &self.root).into());
        }
        Ok(())
    }

    pub(crate) fn verify_exact_commit(
        &self,
        commit: &CommitOid,
        operation: GitOperation,
    ) -> Result<bool, GitError> {
        let revision = format!("{}^{{commit}}", commit.as_str());
        let stdout = self.read_bounded(
            self.object_command()
                .args(["rev-parse", "--verify", "--end-of-options"])
                .arg(revision),
            operation,
            65,
        )?;
        Ok(stdout.strip_suffix(b"\n") == Some(commit.as_str().as_bytes()))
    }

    pub(crate) fn object_command(&self) -> Command {
        let mut command = self.command();
        command.arg("--no-replace-objects");
        command
    }

    pub(crate) fn read_bounded(
        &self,
        command: &mut Command,
        operation: GitOperation,
        limit: usize,
    ) -> Result<Vec<u8>, GitError> {
        let output = run_bounded(
            command,
            operation,
            &self.root,
            limit,
            &CancellationToken::new(),
        )?;
        checked_stdout(output, operation, &self.root)
    }

    pub(crate) fn invalid_output(&self, operation: GitOperation, reason: &'static str) -> GitError {
        GitError::InvalidOutput {
            operation,
            directory: self.root.clone(),
            reason,
        }
    }

    fn new_worktree_destination(&self, path: &Path) -> Result<PathBuf, AddWorktreeError> {
        let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else {
            return Err(AddWorktreeError::InvalidDestination { path: path.into() });
        };
        if !path.is_absolute() {
            return Err(AddWorktreeError::InvalidDestination { path: path.into() });
        }
        let root = self
            .root
            .canonicalize()
            .map_err(|source| inspect_path(&self.root, source))?;
        let parent = parent
            .canonicalize()
            .map_err(|source| inspect_path(parent, source))?;
        if !parent
            .metadata()
            .map_err(|source| inspect_path(&parent, source))?
            .is_dir()
        {
            return Err(inspect_path(&parent, io::ErrorKind::NotADirectory.into()));
        }
        let destination = parent.join(name);
        if destination.starts_with(root) {
            return Err(AddWorktreeError::InsideSource { path: destination });
        }
        match fs::symlink_metadata(&destination) {
            Ok(_) => Err(AddWorktreeError::DestinationExists { path: destination }),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(destination),
            Err(source) => Err(inspect_path(&destination, source)),
        }
    }

    fn command(&self) -> Command {
        let mut git = command(&self.root);
        git.arg("--git-dir")
            .arg(&self.git_dir)
            .arg("--work-tree")
            .arg(&self.root);
        git
    }
}

fn inspect_path(path: &Path, source: io::Error) -> AddWorktreeError {
    AddWorktreeError::InspectPath {
        path: path.into(),
        source,
    }
}

fn discovery_path(output: &[u8], directory: &Path) -> Result<PathBuf, GitError> {
    output
        .strip_suffix(b"\n")
        .and_then(|path| git_path(path).ok())
        .filter(|path| path.is_absolute())
        .ok_or_else(|| GitError::InvalidOutput {
            operation: GitOperation::Discover,
            directory: directory.into(),
            reason: "expected an absolute path followed by a newline",
        })
}

fn command(directory: &Path) -> Command {
    let mut command = Command::new("git");
    command
        .current_dir(directory)
        .stdin(Stdio::null())
        .env("LC_ALL", "C")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_NO_LAZY_FETCH", "1")
        .env("GIT_ALLOW_PROTOCOL", "")
        .args(["--no-pager", "--no-optional-locks"]);
    // Команды должны относиться к переданному каталогу, даже если Agentor
    // запущен из Git-хука с окружением другого репозитория.
    for name in [
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_COMMON_DIR",
        "GIT_INDEX_FILE",
        "GIT_OBJECT_DIRECTORY",
        "GIT_ALTERNATE_OBJECT_DIRECTORIES",
        "GIT_IMPLICIT_WORK_TREE",
        "GIT_PREFIX",
    ] {
        command.env_remove(name);
    }
    command
}

fn run(
    command: &mut Command,
    operation: GitOperation,
    directory: &Path,
) -> Result<Output, GitError> {
    // Structured listings must be complete: never parse a prefix as a clean tree.
    run_bounded(
        command,
        operation,
        directory,
        64 * 1024 * 1024,
        &CancellationToken::new(),
    )
}

fn run_bounded(
    command: &mut Command,
    operation: GitOperation,
    directory: &Path,
    limit: usize,
    cancellation: &CancellationToken,
) -> Result<Output, GitError> {
    let started = std::time::Instant::now();
    agentor_diagnostics::info!(event = "git_started", ?operation, directory = %directory.display(), limit_bytes = limit);
    // Command's builder methods return &mut Self; hand the single-use builder to the supervisor.
    let command = std::mem::replace(command, Command::new("git"));
    let output = agentor_process::bounded_output(command, limit, 8192, cancellation)
        .inspect_err(|error| agentor_diagnostics::warn!(event = "git_failed", ?operation, kind = ?error.kind()))
        .map_err(|source| GitError::Run {
            operation,
            directory: directory.into(),
            source,
        })?
        .ok_or_else(|| {
            agentor_diagnostics::warn!(
                event = "git_failed",
                ?operation,
                reason = "stdout_limit",
                limit_bytes = limit
            );
            GitError::InvalidOutput {
                operation,
                directory: directory.into(),
                reason: "stdout exceeded its byte limit",
            }
        })?;
    agentor_diagnostics::info!(event = "git_finished", ?operation, status = ?output.status, elapsed_ms = started.elapsed().as_millis() as u64, stdout_bytes = output.stdout.len(), stderr_bytes = output.stderr.len());
    Ok(output)
}

fn checked_stdout(
    output: Output,
    operation: GitOperation,
    directory: &Path,
) -> Result<Vec<u8>, GitError> {
    if !output.status.success() {
        return Err(failed(output, operation, directory));
    }
    Ok(output.stdout)
}

fn failed(output: Output, operation: GitOperation, directory: &Path) -> GitError {
    GitError::Failed {
        operation,
        directory: directory.into(),
        exit_status: output.status,
        stderr: String::from_utf8_lossy(&output.stderr).trim_end().into(),
    }
}
