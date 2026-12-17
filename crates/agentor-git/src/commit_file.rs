use std::ffi::OsString;
use std::str;

use thiserror::Error;

use crate::oid::{CommitOid, is_full_hex_oid};
use crate::path::RepositoryPath;
use crate::repository::{GitError, GitOperation, Repository};

/// Сырые байты blob и признак исполнения из режима записи в дереве Git.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommitFile {
    pub bytes: Vec<u8>,
    pub executable: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommitEntryKind {
    Symlink,
    Tree,
    Submodule,
}

#[derive(Debug, Error)]
pub enum ReadCommitFileError {
    #[error("{oid:?} does not resolve to a commit with that exact object ID")]
    CommitMismatch { oid: CommitOid },
    #[error("expected a regular file, found {kind:?}")]
    NotRegularFile { kind: CommitEntryKind },
    #[error("committed file is {size} bytes, exceeding the {limit}-byte limit")]
    TooLarge { size: u64, limit: usize },
    #[error(transparent)]
    Git(#[from] GitError),
}

/// Читает файлы одного проверенного коммита из заимствованного репозитория.
/// Хранит точный OID, но не удерживает объекты от удаления из базы Git.
#[derive(Debug)]
pub struct CommitReader<'repo> {
    repository: &'repo Repository,
    commit: CommitOid,
}

impl Repository {
    /// Проверяет точный OID коммита в локальной базе Git без подмен объектов.
    /// Полученный reader переиспользует проверку при чтении нескольких файлов.
    pub fn open_commit(&self, commit: &CommitOid) -> Result<CommitReader<'_>, ReadCommitFileError> {
        if !self.verify_exact_commit(commit, GitOperation::VerifyFileCommit)? {
            return Err(ReadCommitFileError::CommitMismatch {
                oid: commit.clone(),
            });
        }
        Ok(CommitReader {
            repository: self,
            commit: commit.clone(),
        })
    }

    /// Читает обычный файл по буквальному пути из указанного точного коммита.
    /// Для нескольких файлов одного коммита используйте [`Self::open_commit`].
    /// Семантика чтения и лимита описана в [`CommitReader::read_file`].
    pub fn read_commit_file(
        &self,
        commit: &CommitOid,
        path: &RepositoryPath,
        limit: usize,
    ) -> Result<Option<CommitFile>, ReadCommitFileError> {
        self.open_commit(commit)?.read_file(path, limit)
    }
}

impl CommitReader<'_> {
    /// Читает обычный файл по буквальному пути из проверенного коммита.
    /// `Ok(None)` означает, что записи по этому пути нет. Symlink, дерево и
    /// submodule по точному пути дают `NotRegularFile`; symlink и submodule
    /// не обходятся как каталоги. Ошибки Git и отсутствующие локальные
    /// объекты не считаются отсутствием файла.
    ///
    /// Использует локальную базу объектов без подмен, checkout, фильтров и
    /// хуков. Если размер больше `limit`, содержимое не запрашивается.
    /// Нулевой лимит допускает чтение только пустого файла.
    pub fn read_file(
        &self,
        path: &RepositoryPath,
        limit: usize,
    ) -> Result<Option<CommitFile>, ReadCommitFileError> {
        let repository = self.repository;
        let commit = self.commit.as_str();
        let path_bytes = path.as_os_str().as_encoded_bytes();
        // Git for Windows normalizes backslashes even with --literal-pathspecs.
        // An explicit zero prefix keeps Git from normalizing the literal suffix.
        let mut literal_path = OsString::from(":(literal,prefix:0)");
        literal_path.push(path.as_os_str());
        let operation = GitOperation::FindCommitFile;
        let stdout = repository.read_bounded(
            repository
                .object_command()
                .env_remove("GIT_LITERAL_PATHSPECS")
                .env_remove("GIT_GLOB_PATHSPECS")
                .env_remove("GIT_NOGLOB_PATHSPECS")
                .env_remove("GIT_ICASE_PATHSPECS")
                .args(["ls-tree", "--full-tree", "-z", "-l"])
                .arg(commit)
                .arg("--")
                .arg(literal_path),
            operation,
            path_bytes.len().saturating_add(128),
        )?;
        let Some(entry) = parse_entry(&stdout, path_bytes, commit.len())
            .map_err(|reason| repository.invalid_output(operation, reason))?
        else {
            return Ok(None);
        };
        let executable = entry
            .executable
            .map_err(|kind| ReadCommitFileError::NotRegularFile { kind })?;
        let size = entry.size.parse::<u64>().map_err(|_| {
            repository.invalid_output(operation, "missing or invalid local blob size")
        })?;
        let length = usize::try_from(size)
            .ok()
            .filter(|&length| length <= limit)
            .ok_or(ReadCommitFileError::TooLarge { size, limit })?;

        let operation = GitOperation::ReadCommitBlob;
        // ls-tree reports the type implied by the mode. Check the actual
        // object type so a malformed tree cannot make cat-file peel a tag.
        let object_type = repository.read_bounded(
            repository
                .object_command()
                .args(["cat-file", "-t", entry.oid]),
            operation,
            16,
        )?;
        if object_type != b"blob\n" {
            return Err(repository
                .invalid_output(operation, "expected a blob object")
                .into());
        }
        let bytes = repository.read_bounded(
            repository
                .object_command()
                .args(["cat-file", "blob", entry.oid]),
            operation,
            length,
        )?;
        if bytes.len() != length {
            return Err(repository
                .invalid_output(operation, "blob is shorter than its reported size")
                .into());
        }
        Ok(Some(CommitFile { bytes, executable }))
    }
}

struct TreeEntry<'a> {
    executable: Result<bool, CommitEntryKind>,
    oid: &'a str,
    size: &'a str,
}

fn parse_entry<'a>(
    stdout: &'a [u8],
    path: &[u8],
    oid_width: usize,
) -> Result<Option<TreeEntry<'a>>, &'static str> {
    if stdout.is_empty() {
        return Ok(None);
    }
    let record = stdout
        .strip_suffix(b"\0")
        .ok_or("unterminated tree record")?;
    let separator = record
        .iter()
        .position(|&byte| byte == b'\t')
        .ok_or("missing tree path separator")?;
    if &record[separator + 1..] != path {
        return Err("expected a single tree entry for the exact path");
    }
    let metadata = str::from_utf8(&record[..separator]).map_err(|_| "invalid tree metadata")?;
    let mut fields = metadata.split_ascii_whitespace();
    let (Some(mode), Some(kind), Some(oid), Some(size), None) = (
        fields.next(),
        fields.next(),
        fields.next(),
        fields.next(),
        fields.next(),
    ) else {
        return Err("invalid tree metadata");
    };
    if oid.len() != oid_width || !is_full_hex_oid(oid.as_bytes()) {
        return Err("invalid tree object ID");
    }
    let executable = match (mode, kind) {
        ("100644", "blob") => Ok(false),
        ("100755", "blob") => Ok(true),
        ("120000", "blob") => Err(CommitEntryKind::Symlink),
        ("040000", "tree") => Err(CommitEntryKind::Tree),
        ("160000", "commit") => Err(CommitEntryKind::Submodule),
        _ => return Err("unexpected tree entry mode or type"),
    };
    Ok(Some(TreeEntry {
        executable,
        oid,
        size,
    }))
}
