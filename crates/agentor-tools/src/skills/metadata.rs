use std::io::{self, BufRead, BufReader, Read};

use globset::{GlobBuilder, GlobSet, GlobSetBuilder};
use serde::Deserialize;

const HEADER_BYTES: u64 = 4096;

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub(super) struct Metadata {
    pub name: Option<String>,
    pub description: Option<String>,
    #[serde(default)]
    pub disable_model_invocation: bool,
    pub user_invocable: Option<bool>,
    pub argument_hint: Option<String>,
    pub paths: Option<Paths>,
}

// Preserve plain Markdown and partially documented legacy skills. Present but malformed
// front matter cannot be interpreted as granting model invocation.
impl Metadata {
    pub fn read(reader: impl Read) -> io::Result<Self> {
        let mut reader = BufReader::new(reader.take(HEADER_BYTES + 1));
        let mut line = Vec::new();
        reader.read_until(b'\n', &mut line)?;
        let first = without_newline(&line);
        if first.strip_prefix(b"\xef\xbb\xbf").unwrap_or(first) != b"---" {
            return Ok(Self::default());
        }
        let mut bytes = line.len() as u64;
        let mut header = Vec::new();
        loop {
            line.clear();
            let n = reader.read_until(b'\n', &mut line)?;
            bytes += n as u64;
            if n == 0 || bytes > HEADER_BYTES || line.contains(&0) {
                return Err(invalid_metadata());
            }
            if matches!(without_newline(&line), b"---" | b"...") {
                break;
            }
            header.extend_from_slice(&line);
        }
        let header = std::str::from_utf8(&header).map_err(|_| invalid_metadata())?;
        if header.trim().is_empty() {
            return Ok(Self::default());
        }
        serde_saphyr::from_str(header).map_err(|_| invalid_metadata())
    }
}

fn without_newline(line: &[u8]) -> &[u8] {
    let line = line.strip_suffix(b"\n").unwrap_or(line);
    line.strip_suffix(b"\r").unwrap_or(line)
}

fn invalid_metadata() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "invalid skill front matter")
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
pub(super) enum Paths {
    Many(Vec<String>),
    One(String),
}

impl Paths {
    pub fn compile(self) -> io::Result<GlobSet> {
        let patterns = match self {
            Self::Many(patterns) => patterns,
            Self::One(pattern) => pattern.lines().map(str::to_owned).collect(),
        };
        let mut globs = GlobSetBuilder::new();
        for pattern in patterns {
            let pattern = pattern.trim();
            if pattern.is_empty() || pattern.starts_with('/') || pattern.contains('\\') {
                return Err(invalid_metadata());
            }
            let glob = GlobBuilder::new(pattern)
                .literal_separator(true)
                .build()
                .map_err(|_| invalid_metadata())?;
            globs.add(glob);
        }
        globs.build().map_err(|_| invalid_metadata())
    }
}

pub(super) fn summary(text: Option<String>, limit: usize) -> Option<String> {
    let text = text?;
    if text
        .chars()
        .any(|c| c.is_control() && !matches!(c, '\t' | '\n' | '\r'))
    {
        return None;
    }
    let normalized = text.split_whitespace().collect::<Vec<_>>().join(" ");
    (!normalized.is_empty() && normalized.len() <= limit).then_some(normalized)
}
