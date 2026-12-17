use std::path::PathBuf;

use crate::oid::is_full_hex_oid;
use crate::path::git_path;

/// Запись `git worktree list`. Путь может уже отсутствовать на диске.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Worktree {
    /// Абсолютный путь, выданный Git.
    pub path: PathBuf,
    pub head: WorktreeHead,
    pub locked: Option<WorktreeFlag>,
    pub prunable: Option<WorktreeFlag>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorktreeHead {
    Bare,
    Branch {
        /// Полное имя ссылки (например, `refs/heads/main`) в байтах Git.
        reference: Vec<u8>,
        /// Полный ID коммита, либо `None`, если Git выдал нулевой ID.
        commit: Option<String>,
    },
    Detached {
        /// Полный ID коммита, либо `None`, если Git выдал нулевой ID.
        commit: Option<String>,
    },
}

/// Присутствующий флаг. Git может не указать причину.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorktreeFlag {
    /// Причина в байтах Git; может содержать переводы строк.
    pub reason: Option<Vec<u8>>,
}

impl Worktree {
    pub(crate) fn parse_list(output: &[u8]) -> Result<Vec<Self>, &'static str> {
        let output = output
            .strip_suffix(b"\0")
            .ok_or("unterminated worktree record")?;
        let mut fields = output.split(|&byte| byte == 0);
        let mut worktrees = Vec::new();
        while let Some(field) = fields.next() {
            let path = field
                .strip_prefix(b"worktree ")
                .ok_or("missing worktree path")?;
            let path = git_path(path)?;
            if !path.is_absolute() {
                return Err("expected an absolute worktree path");
            }

            let head = parse_head(&mut fields)?;

            let mut locked = None;
            let mut prunable = None;
            loop {
                let field = fields.next().ok_or("missing worktree record separator")?;
                if field.is_empty() {
                    break;
                }
                let mut parts = field.splitn(2, |&byte| byte == b' ');
                let flag = match parts.next() {
                    Some(b"locked") => &mut locked,
                    Some(b"prunable") => &mut prunable,
                    _ => return Err("unknown worktree attribute"),
                };
                if flag.is_some() {
                    return Err("duplicate worktree attribute");
                }
                *flag = Some(WorktreeFlag {
                    reason: parts.next().map(Vec::from),
                });
            }
            worktrees.push(Self {
                path,
                head,
                locked,
                prunable,
            });
        }
        Ok(worktrees)
    }
}

fn parse_head<'a>(
    fields: &mut impl Iterator<Item = &'a [u8]>,
) -> Result<WorktreeHead, &'static str> {
    let field = fields
        .next()
        .ok_or("missing HEAD or bare worktree attribute")?;
    if field == b"bare" {
        return Ok(WorktreeHead::Bare);
    }

    let id = field
        .strip_prefix(b"HEAD ")
        .ok_or("missing HEAD or bare worktree attribute")?;
    let commit = parse_commit(id)?;
    let state = fields
        .next()
        .ok_or("missing branch or detached worktree attribute")?;
    if state == b"detached" {
        return Ok(WorktreeHead::Detached { commit });
    }
    let reference = state
        .strip_prefix(b"branch ")
        .filter(|reference| !reference.is_empty())
        .ok_or("missing branch or detached worktree attribute")?;
    Ok(WorktreeHead::Branch {
        reference: reference.into(),
        commit,
    })
}

fn parse_commit(id: &[u8]) -> Result<Option<String>, &'static str> {
    if !is_full_hex_oid(id) {
        return Err("invalid worktree HEAD object ID");
    }
    if id.iter().all(|&byte| byte == b'0') {
        return Ok(None);
    }
    String::from_utf8(id.into())
        .map(Some)
        .map_err(|_| "invalid worktree HEAD object ID")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    const PATH: &[u8] = b"/fixture/work tree";
    #[cfg(windows)]
    const PATH: &[u8] = b"C:/fixture/work tree";

    fn parse_record(fields: &[u8]) -> Result<Vec<Worktree>, &'static str> {
        Worktree::parse_list(&[b"worktree ", PATH, b"\0", fields].concat())
    }

    #[test]
    fn parses_bare_and_sha256_with_optional_flag_reasons() {
        let bare = parse_record(b"bare\0\0");
        assert!(matches!(
            bare.as_deref(),
            Ok([Worktree {
                head: WorktreeHead::Bare,
                ..
            }])
        ));

        let id = "123456789abcdef0".repeat(4);
        let fields = format!("HEAD {id}\0detached\0locked\0prunable line 1\nline 2\0\0");
        let parsed = parse_record(fields.as_bytes());
        assert_eq!(
            parsed,
            Ok(vec![Worktree {
                path: git_path(PATH)
                    .unwrap_or_else(|error| panic!("invalid fixture path: {error}")),
                head: WorktreeHead::Detached { commit: Some(id) },
                locked: Some(WorktreeFlag { reason: None }),
                prunable: Some(WorktreeFlag {
                    reason: Some(b"line 1\nline 2".to_vec())
                }),
            }])
        );
    }

    #[test]
    fn rejects_incomplete_or_conflicting_records() {
        for fields in [
            b"bare\0".as_slice(),
            b"bare\0\0\0",
            b"detached\0\0",
            b"HEAD short\0detached\0\0",
            b"HEAD 0000000000000000000000000000000000000000\0locked\0\0",
            b"HEAD 0000000000000000000000000000000000000000\0branch refs/heads/main\0detached\0\0",
            b"bare\0locked\0locked duplicate\0\0",
        ] {
            assert!(parse_record(fields).is_err(), "accepted {fields:?}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn preserves_native_path_and_git_attribute_bytes() {
        use std::os::unix::ffi::OsStrExt;

        let records = Worktree::parse_list(
            b"worktree /fixture/tab\tnewline\ninvalid\xff\0HEAD 0000000000000000000000000000000000000000\0branch refs/heads/\xfe\0locked reason\xfd\0\0",
        );
        let Ok([entry]) = records.as_deref() else {
            panic!("expected a worktree record: {records:?}");
        };
        assert_eq!(
            entry.path.as_os_str().as_bytes(),
            b"/fixture/tab\tnewline\ninvalid\xff"
        );
        assert_eq!(
            entry.head,
            WorktreeHead::Branch {
                reference: b"refs/heads/\xfe".to_vec(),
                commit: None
            }
        );
        assert_eq!(
            entry.locked,
            Some(WorktreeFlag {
                reason: Some(b"reason\xfd".to_vec())
            })
        );
    }
}
