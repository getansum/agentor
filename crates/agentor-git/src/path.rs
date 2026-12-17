use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};

use thiserror::Error;

/// Буквальный путь в дереве Git от корня репозитория. Использует Git-разделитель
/// `/`; регистр и написание сохраняются. Путь не обращается к файловой системе.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepositoryPath(OsString);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
#[error("expected a nonempty Git-relative path without NUL, empty, '.' or '..' components")]
pub struct InvalidRepositoryPath;

impl RepositoryPath {
    /// На Unix принимает и имена с байтами вне UTF-8. На других платформах
    /// принимает только Unicode, который Git CLI может передать как UTF-8.
    pub fn new(path: impl Into<OsString>) -> Result<Self, InvalidRepositoryPath> {
        let path = path.into();
        let bytes = path.as_encoded_bytes();
        if (cfg!(not(unix)) && path.to_str().is_none())
            || bytes.contains(&0)
            || bytes
                .split(|&byte| byte == b'/')
                .any(|part| matches!(part, b"" | b"." | b".."))
        {
            return Err(InvalidRepositoryPath);
        }
        Ok(Self(path))
    }

    pub fn as_os_str(&self) -> &OsStr {
        &self.0
    }
}

pub(crate) fn git_path(bytes: &[u8]) -> Result<PathBuf, &'static str> {
    if bytes.is_empty() || bytes.contains(&0) {
        return Err("invalid Git path");
    }
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        Ok(PathBuf::from(OsStr::from_bytes(bytes)))
    }
    #[cfg(not(unix))]
    {
        std::str::from_utf8(bytes)
            .map(PathBuf::from)
            .map_err(|_| "Git path is not UTF-8")
    }
}

#[cfg(not(windows))]
pub(crate) fn worktree_argument(path: &Path) -> Option<PathBuf> {
    Some(path.into())
}

#[cfg(windows)]
pub(crate) fn worktree_argument(path: &Path) -> Option<PathBuf> {
    use std::path::{Component, Prefix};

    // Git for Windows не принимает пути с \\?\, которые возвращает canonicalize.
    let mut components = path.components();
    let Component::Prefix(prefix) = components.next()? else {
        return None;
    };
    let mut argument = match prefix.kind() {
        Prefix::VerbatimDisk(drive) => PathBuf::from(format!("{}:\\", char::from(drive))),
        Prefix::VerbatimUNC(server, share) => {
            let mut prefix = OsString::from(r"\\");
            prefix.push(server);
            prefix.push(r"\");
            prefix.push(share);
            prefix.push(r"\");
            PathBuf::from(prefix)
        }
        _ => return None,
    };
    if components.next() != Some(Component::RootDir) {
        return None;
    }
    for component in components {
        let Component::Normal(name) = component else {
            return None;
        };
        let bytes = name.as_encoded_bytes();
        // Обычный Win32 путь не должен указывать на другой файл или поток.
        if bytes.ends_with(b".")
            || bytes.ends_with(b" ")
            || bytes.contains(&b':')
            || bytes.contains(&b'/')
        {
            return None;
        }
        argument.push(name);
    }
    Some(argument)
}
