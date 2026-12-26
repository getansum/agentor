//! Workspace-scoped file suggestions and terminal attachment references.
use std::{
    io,
    path::{Path, PathBuf},
};

use agentor_protocol::{ImageRef, SessionCommand};
use agentor_tools::{OutputLimits, SearchOptions, Workspace};

use crate::media::MediaStore;

/// Read names only, bounded by item and byte budgets, using the existing ignore-aware walker.
pub fn catalog(root: &Path) -> io::Result<Vec<String>> {
    let workspace = Workspace::new(root)?;
    Ok(workspace
        .glob(
            "**/*",
            SearchOptions {
                limits: OutputLimits {
                    max_items: 20_000,
                    max_bytes: 2 * 1024 * 1024,
                },
                ..Default::default()
            },
        )?
        .items
        .into_iter()
        .filter_map(|p| p.into_os_string().into_string().ok())
        .collect())
}

/// Quoted tokens keep spaces and Unicode paths editable in the terminal draft.
pub fn token(path: &str) -> String {
    format!("@{}", serde_json::Value::String(path.into()))
}

fn resolve(root: &Workspace, path: &str) -> io::Result<PathBuf> {
    let path = Path::new(path);
    if path.components().any(|part| !matches!(part, std::path::Component::Normal(name) if !name.eq_ignore_ascii_case(".git"))) {
        return Err(io::Error::other("Expected a relative workspace file"));
    }
    let resolved = root.resolve_file(path)?;
    if resolved != root.root().join(path) {
        return Err(io::Error::other("File mentions do not follow symlinks"));
    }
    Ok(resolved)
}

/// Resolve a suggestion again when accepted, in case the file changed on disk.
pub fn resolve_suggestion(root: &Path, path: &str) -> io::Result<PathBuf> {
    resolve(&Workspace::new(root)?, path)
}

/// Whether an ordinary draft contains a complete attachment token.
pub fn has_token(text: &str) -> bool {
    !text.trim_start().starts_with('/')
        && text.match_indices("@\"").any(|(index, _)| {
            (index == 0 || text[..index].ends_with(char::is_whitespace))
                && quoted(&text[index + 1..]).is_some()
        })
}

/// Lower explicit terminal mentions via the same file attachment representation as Desktop.
pub fn terminal_command(
    root: &Path,
    media: &MediaStore,
    text: &str,
    mut images: Vec<ImageRef>,
) -> io::Result<SessionCommand> {
    let mut paths = Vec::new();
    let mut body = String::new();
    let mut rest = text;
    while let Some(index) = rest.find("@\"") {
        body.push_str(&rest[..index]);
        if (body.is_empty() || body.ends_with(char::is_whitespace))
            && let Some((path, bytes)) = quoted(&rest[index + 1..])
        {
            paths.push(resolve_suggestion(root, &path)?);
            rest = &rest[index + 1 + bytes..];
        } else {
            body.push('@');
            rest = &rest[index + 1..];
        }
    }
    body.push_str(rest);
    if !paths.is_empty() {
        body = body.trim().to_owned();
    }
    for path in paths {
        add_file(media, &path, &mut body, &mut images)?;
    }
    Ok(if images.is_empty() {
        SessionCommand::Send(body)
    } else {
        SessionCommand::SendImages { text: body, images }
    })
}

fn quoted(text: &str) -> Option<(String, usize)> {
    let mut stream = serde_json::Deserializer::from_str(text).into_iter::<String>();
    let path = stream.next()?.ok()?;
    let end = stream.byte_offset();
    (text[end..].is_empty() || text[end..].starts_with(char::is_whitespace)).then_some((path, end))
}

/// Images go through MediaStore; other files become path references, not unrestricted reads.
pub fn add_file(
    media: &MediaStore,
    path: &Path,
    text: &mut String,
    images: &mut Vec<ImageRef>,
) -> io::Result<()> {
    let path = path.canonicalize()?;
    if let Some(image) = media.import_if_image(&path)? {
        images.push(image);
    } else {
        let path = path
            .to_str()
            .ok_or_else(|| io::Error::other("File path is not valid UTF-8"))?;
        text.push_str("\n\nAttached file (read using available tools): ");
        text.push_str(&serde_json::to_string(path)?);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use agentor_protocol::file_completion::{matches, query};

    #[test]
    fn completes_and_attaches_only_workspace_files() -> io::Result<()> {
        let root = tempfile::tempdir()?;
        let root = root.path();
        for path in ["design notes.md", "ignored.md"] {
            std::fs::write(root.join(path), "not sent")?;
        }
        std::fs::write(root.join(".gitignore"), "ignored.md\n")?;
        assert_eq!(matches(&catalog(root)?, "design"), ["design notes.md"]);
        assert_eq!(matches(&catalog(root)?, "dsnnts"), ["design notes.md"]);
        assert!(matches(&catalog(root)?, "ignored").is_empty());
        assert_eq!(
            query("Привет @des after", "Привет @de".len()),
            Some(("Привет ".len().."Привет @des".len(), "de"))
        );
        assert!(query("a@example", 9).is_none());
        let media = MediaStore::new(root);
        let text = format!("Review {}", token("design notes.md"));
        assert!(
            matches!(terminal_command(root, &media, &text, vec![])?, SessionCommand::Send(s) if s.starts_with("Review\n\nAttached file") && s.contains("design notes.md") && !s.contains("not sent"))
        );
        assert!(terminal_command(root, &media, &token("../outside"), vec![]).is_err());
        Ok(())
    }
}
