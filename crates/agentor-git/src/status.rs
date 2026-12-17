use std::path::{Path, PathBuf};

use crate::path::git_path;

/// Снимок выданного Git статуса. Порядок записей соответствует выводу Git.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepositoryStatus {
    entries: Vec<StatusEntry>,
}

#[cfg(all(test, unix))]
#[test]
fn preserves_non_utf8_bytes_in_porcelain_output() -> Result<(), &'static str> {
    use std::os::unix::ffi::OsStrExt;

    let status = RepositoryStatus::parse(b"? file\nwith\t\xffbyte\0")?;
    let [StatusEntry::Untracked { path }] = status.entries() else {
        return Err("expected one untracked path");
    };
    assert_eq!(path.as_os_str().as_bytes(), b"file\nwith\t\xffbyte");
    Ok(())
}

impl RepositoryStatus {
    pub fn entries(&self) -> &[StatusEntry] {
        &self.entries
    }

    pub fn is_clean(&self) -> bool {
        self.entries.is_empty()
    }

    pub(crate) fn parse(output: &[u8]) -> Result<Self, &'static str> {
        let mut entries = Vec::new();
        if output.is_empty() {
            return Ok(Self { entries });
        }
        let output = output
            .strip_suffix(b"\0")
            .ok_or("unterminated status record")?;
        let mut records = output.split(|&byte| byte == 0);
        while let Some(record) = records.next() {
            let entry = match record {
                [b'1', b' ', rest @ ..] => {
                    let [xy, submodule, _, _, _, _, _, path] = fields(rest)?;
                    StatusEntry::Tracked {
                        path: git_path(path)?,
                        changes: changes(xy, submodule)?,
                    }
                }
                [b'2', b' ', rest @ ..] => {
                    let [xy, submodule, _, _, _, _, _, score, path] = fields(rest)?;
                    let original_path = records.next().ok_or("missing original path")?;
                    StatusEntry::RenamedOrCopied {
                        path: git_path(path)?,
                        original_path: git_path(original_path)?,
                        changes: changes(xy, submodule)?,
                        kind: match score.first() {
                            Some(b'R') => RenameKind::Rename,
                            Some(b'C') => RenameKind::Copy,
                            _ => return Err("invalid rename or copy score"),
                        },
                    }
                }
                [b'u', b' ', rest @ ..] => {
                    let [xy, submodule, _, _, _, _, _, _, _, path] = fields(rest)?;
                    StatusEntry::Unmerged {
                        path: git_path(path)?,
                        conflict: conflict(xy)?,
                        submodule: submodule_status(submodule)?,
                    }
                }
                [b'?', b' ', path @ ..] => StatusEntry::Untracked {
                    path: git_path(path)?,
                },
                _ => return Err("unknown status record type"),
            };
            entries.push(entry);
        }
        Ok(Self { entries })
    }
}

/// Запись porcelain v2. Все пути относительны корню рабочего дерева.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StatusEntry {
    Tracked {
        path: PathBuf,
        changes: TrackedChanges,
    },
    RenamedOrCopied {
        path: PathBuf,
        original_path: PathBuf,
        changes: TrackedChanges,
        kind: RenameKind,
    },
    Unmerged {
        path: PathBuf,
        conflict: Conflict,
        submodule: Option<SubmoduleStatus>,
    },
    Untracked {
        path: PathBuf,
    },
}

impl StatusEntry {
    pub fn path(&self) -> &Path {
        match self {
            Self::Tracked { path, .. }
            | Self::RenamedOrCopied { path, .. }
            | Self::Unmerged { path, .. }
            | Self::Untracked { path } => path,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TrackedChanges {
    /// Разница между `HEAD` и индексом.
    pub index: Change,
    /// Разница между индексом и рабочим деревом.
    pub worktree: Change,
    pub submodule: Option<SubmoduleStatus>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Change {
    Unmodified,
    Modified,
    TypeChanged,
    Added,
    Deleted,
    Renamed,
    Copied,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RenameKind {
    Rename,
    Copy,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Conflict {
    BothDeleted,
    AddedByUs,
    DeletedByThem,
    AddedByThem,
    DeletedByUs,
    BothAdded,
    BothModified,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SubmoduleStatus {
    pub commit_changed: bool,
    pub tracked_changes: bool,
    pub untracked_files: bool,
}

fn fields<const N: usize>(record: &[u8]) -> Result<[&[u8]; N], &'static str> {
    let mut fields = [b"".as_slice(); N];
    let mut parts = record.splitn(N, |&byte| byte == b' ');
    for field in &mut fields {
        *field = parts
            .next()
            .filter(|part| !part.is_empty())
            .ok_or("incomplete status record")?;
    }
    Ok(fields)
}

fn changes(xy: &[u8], submodule: &[u8]) -> Result<TrackedChanges, &'static str> {
    let [index, worktree] = xy else {
        return Err("invalid index and worktree status");
    };
    Ok(TrackedChanges {
        index: change(*index)?,
        worktree: change(*worktree)?,
        submodule: submodule_status(submodule)?,
    })
}

fn change(status: u8) -> Result<Change, &'static str> {
    match status {
        b'.' => Ok(Change::Unmodified),
        b'M' => Ok(Change::Modified),
        b'T' => Ok(Change::TypeChanged),
        b'A' => Ok(Change::Added),
        b'D' => Ok(Change::Deleted),
        b'R' => Ok(Change::Renamed),
        b'C' => Ok(Change::Copied),
        _ => Err("unknown index or worktree status"),
    }
}

fn conflict(xy: &[u8]) -> Result<Conflict, &'static str> {
    match xy {
        b"DD" => Ok(Conflict::BothDeleted),
        b"AU" => Ok(Conflict::AddedByUs),
        b"UD" => Ok(Conflict::DeletedByThem),
        b"UA" => Ok(Conflict::AddedByThem),
        b"DU" => Ok(Conflict::DeletedByUs),
        b"AA" => Ok(Conflict::BothAdded),
        b"UU" => Ok(Conflict::BothModified),
        _ => Err("unknown merge conflict status"),
    }
}

fn submodule_status(field: &[u8]) -> Result<Option<SubmoduleStatus>, &'static str> {
    match field {
        b"N..." => Ok(None),
        [
            b'S',
            commit @ (b'.' | b'C'),
            tracked @ (b'.' | b'M'),
            untracked @ (b'.' | b'U'),
        ] => Ok(Some(SubmoduleStatus {
            commit_changed: *commit == b'C',
            tracked_changes: *tracked == b'M',
            untracked_files: *untracked == b'U',
        })),
        _ => Err("invalid submodule status"),
    }
}
