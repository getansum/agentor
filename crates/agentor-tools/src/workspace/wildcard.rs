//! `*` in the paths of read-only file tools, for names the model cannot know, such as
//! the hashed registry directory of Cargo. A path stands for exactly one target, so
//! approval and use always concern a real name.
use std::{
    fs, io,
    path::{Component, Path, PathBuf},
};

/// Directory entries examined for one path.
const MAX_ENTRIES: usize = 10_000;
/// Names listed when a path is ambiguous.
const MAX_LISTED: usize = 5;

pub(super) fn is_pattern(path: &Path) -> bool {
    path.as_os_str().as_encoded_bytes().contains(&b'*')
}

/// Resolves an absolute path with `*` inside its components to the only existing match.
/// An existing literal name wins. As in a shell, `*` does not match a leading dot.
/// Names below `visible` may appear in errors; elsewhere only their number does.
pub(super) fn expand(path: &Path, visible: &Path) -> io::Result<PathBuf> {
    if fs::symlink_metadata(path).is_ok() {
        return Ok(path.to_path_buf());
    }
    let mut found = vec![PathBuf::new()];
    let mut examined = 0;
    for component in path.components() {
        let pattern = match component {
            Component::Normal(name) if is_pattern(Path::new(name)) => name,
            other => {
                for path in &mut found {
                    path.push(other);
                }
                continue;
            }
        };
        let pattern = pattern
            .to_str()
            .ok_or_else(|| invalid("a path with * must be UTF-8".into()))?;
        if pattern.contains("**") {
            return Err(invalid(
                "** is not supported in path; use * for one component, or glob".into(),
            ));
        }
        let glob = pattern
            .split('*')
            .map(globset::escape)
            .collect::<Vec<_>>()
            .join("*");
        let matcher = globset::Glob::new(&glob)
            .map_err(|error| invalid(error.to_string()))?
            .compile_matcher();
        let mut next = Vec::new();
        for directory in &found {
            // An unreadable or missing directory simply holds no match.
            for entry in fs::read_dir(directory).into_iter().flatten().flatten() {
                examined += 1;
                if examined > MAX_ENTRIES {
                    return Err(invalid("path with * is too broad; name more of it".into()));
                }
                let name = entry.file_name();
                let hidden = name.as_encoded_bytes().starts_with(b".");
                if (!hidden || pattern.starts_with('.')) && matcher.is_match(&name) {
                    next.push(directory.join(name));
                }
            }
        }
        found = next;
    }
    found.retain(|path| fs::symlink_metadata(path).is_ok());
    found.sort();
    match found.as_slice() {
        [only] => Ok(only.clone()),
        [] => Err(io::Error::new(
            io::ErrorKind::NotFound,
            "nothing matches the path with *",
        )),
        many => {
            let names: Vec<_> = many
                .iter()
                .filter_map(|path| path.strip_prefix(visible).ok())
                .take(MAX_LISTED)
                .map(|path| path.to_string_lossy())
                .collect();
            let listed = if names.is_empty() {
                String::new()
            } else {
                format!(" ({})", names.join(", "))
            };
            Err(invalid(format!(
                "path with * matches {} entries{listed}; it must match one, so name more of it",
                many.len()
            )))
        }
    }
}

fn invalid(message: String) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}
