//! Scoped source loading for Rust declaration indexing.

use std::{
    fs::File,
    io::{self, Read},
    path::Path,
};

use crate::{OutputLimits, Workspace};
use thiserror::Error;

mod background;

pub use background::{LoadError, WorkspaceSymbols};

pub const SOURCE_LIMITS: OutputLimits = OutputLimits {
    max_items: 32_768,
    max_bytes: 512 * 1024,
};

// A complete accepted file can have a CRLF terminator on each line.
const MAX_RAW_BYTES: usize = SOURCE_LIMITS.max_bytes + 2 * SOURCE_LIMITS.max_items;

#[derive(Debug, Error)]
pub enum ReadError {
    #[error("expected a Rust source file (.rs)")]
    Extension,
    #[error(transparent)]
    Read(#[from] io::Error),
    #[error("incomplete source read")]
    SourceLimit,
}

/// Read a complete `.rs` file through `Workspace`, with LF restored after each line.
/// The byte limit counts line text only. Partial source is never returned.
pub fn read(workspace: &Workspace, path: &Path) -> Result<String, ReadError> {
    if path.extension().is_none_or(|extension| extension != "rs") {
        return Err(ReadError::Extension);
    }
    let mut bytes = Vec::new();
    File::open(workspace.resolve_file(path)?)?
        .take((MAX_RAW_BYTES + 1) as u64)
        .read_to_end(&mut bytes)?;
    if bytes.len() > MAX_RAW_BYTES {
        return Err(ReadError::SourceLimit);
    }

    let mut source = String::new();
    let mut remaining = SOURCE_LIMITS.max_bytes;
    for (number, line) in bytes.split_inclusive(|&byte| byte == b'\n').enumerate() {
        if number == SOURCE_LIMITS.max_items {
            return Err(ReadError::SourceLimit);
        }
        let body = line
            .strip_suffix(b"\n")
            .map_or(line, |body| body.strip_suffix(b"\r").unwrap_or(body));
        if body.contains(&0) {
            return Err(
                io::Error::new(io::ErrorKind::InvalidData, "binary file (NUL byte)").into(),
            );
        }
        let text = str::from_utf8(body)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
        remaining = remaining
            .checked_sub(text.len())
            .ok_or(ReadError::SourceLimit)?;
        source.push_str(text);
        source.push('\n');
    }
    Ok(source)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bounds_raw_reads_and_preserves_crlf_and_line_text_limits() {
        let dir = tempfile::tempdir().unwrap();
        let workspace = Workspace::new(dir.path()).unwrap();
        let path = Path::new("lib.rs");
        let file = dir.path().join(path);
        let line = "x".repeat(SOURCE_LIMITS.max_bytes);
        let terminators = "\r\n".repeat(SOURCE_LIMITS.max_items);
        std::fs::write(&file, format!("{line}{terminators}")).unwrap();
        assert_eq!(
            read(&workspace, path).unwrap(),
            format!("{line}{}", "\n".repeat(SOURCE_LIMITS.max_items))
        );

        for oversized in [
            format!("{line}{terminators}x"),
            "\n".repeat(SOURCE_LIMITS.max_items + 1),
        ] {
            std::fs::write(&file, oversized).unwrap();
            assert!(matches!(
                read(&workspace, path),
                Err(ReadError::SourceLimit)
            ));
        }
        std::fs::write(&file, "fn tail() {}\r").unwrap();
        assert_eq!(read(&workspace, path).unwrap(), "fn tail() {}\r\n");
    }
}
