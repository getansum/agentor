use std::{
    fs::{self, File},
    io,
    path::{Component, Path, PathBuf},
};

/// Only ordinary descendants of the configured anchor, never private runtime state.
pub(super) fn checked_relative(path: &Path) -> io::Result<&Path> {
    if path.as_os_str().is_empty()
        || crate::is_private_state(path)
        || path
            .components()
            .any(|c| !matches!(c, Component::Normal(name) if ordinary_name(name)))
    {
        return Err(denied());
    }
    Ok(path)
}

fn ordinary_name(name: &std::ffi::OsStr) -> bool {
    #[cfg(windows)]
    if !crate::workspace::ordinary_windows_name(name) {
        return false;
    }
    !name
        .as_encoded_bytes()
        .iter()
        .any(|&b| matches!(b, b':' | b'\\' | 0))
}

/// Resolve the nearest existing ancestor before reattaching a missing suffix.
pub(super) fn canonicalize_with_missing(path: &Path) -> io::Result<PathBuf> {
    let mut tail = Vec::new();
    let mut next = path;
    loop {
        match next.canonicalize() {
            Ok(mut resolved) => {
                resolved.extend(tail.into_iter().rev());
                return Ok(resolved);
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                let name = next.file_name().ok_or_else(denied)?;
                next = next.parent().ok_or_else(denied)?;
                tail.push(name);
            }
            Err(error) => return Err(error),
        }
    }
}

/// Return a directory suitable for discovery, without traversing symlinks below the anchor.
pub(super) fn directory(anchor: &Path, relative: &Path) -> io::Result<PathBuf> {
    let path = checked_path(anchor, relative)?;
    if !fs::metadata(&path)?.is_dir() {
        return Err(denied());
    }
    Ok(path)
}

fn checked_path(anchor: &Path, relative: &Path) -> io::Result<PathBuf> {
    let mut path = anchor.to_owned();
    for part in checked_relative(relative)?.components() {
        path.push(part);
        let metadata = fs::symlink_metadata(&path)?;
        if is_link(&metadata) {
            return Err(denied());
        }
    }
    // Also detect aliases to reserved locations on filesystems that support them.
    let canonical = path.canonicalize()?;
    checked_relative(canonical.strip_prefix(anchor).map_err(|_| denied())?)?;
    Ok(canonical)
}

fn is_link(metadata: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
        if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return true;
        }
    }
    metadata.is_symlink()
}

/// Open all components relative to already-open directory handles where supported.
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(super) fn open(anchor: &Path, relative: &Path) -> io::Result<File> {
    use rustix::fs::{Mode, OFlags, open, openat};

    // Validate the whole path first and use O_NOFOLLOW even if links appear after validation.
    let mut components = checked_relative(relative)?.components().peekable();
    let dir_flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let mut dir = open(anchor, dir_flags, Mode::empty())?;
    while let Some(part) = components.next() {
        if components.peek().is_some() {
            dir = openat(&dir, part.as_os_str(), dir_flags, Mode::empty())?;
        } else {
            let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
            let file = File::from(openat(&dir, part.as_os_str(), flags, Mode::empty())?);
            return regular(file);
        }
    }
    Err(denied())
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub(super) fn open(anchor: &Path, relative: &Path) -> io::Result<File> {
    let path = checked_path(anchor, relative)?;
    if !fs::metadata(&path)?.is_file() {
        return Err(denied());
    }
    regular(File::open(path)?)
}

fn regular(file: File) -> io::Result<File> {
    if !file.metadata()?.is_file() {
        return Err(denied());
    }
    Ok(file)
}

fn denied() -> io::Error {
    io::Error::new(
        io::ErrorKind::PermissionDenied,
        "expected a regular path within the skill source, without links or private state",
    )
}
