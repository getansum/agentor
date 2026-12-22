//! Bounded Rust declaration maps for explicitly selected workspace files.

use std::{
    fmt, io,
    path::{Path, PathBuf},
};

use agentor_index::IndexError;
pub use agentor_index::SymbolKind;
pub use agentor_tools::OutputLimits;
use thiserror::Error;

use agentor_tools::Workspace;
pub use agentor_tools::builtin::rust_source::SOURCE_LIMITS;
use agentor_tools::builtin::rust_source::{LoadError, ReadError, WorkspaceSymbols};

pub const MAX_PATHS: usize = 8;

#[derive(Debug, Error)]
pub enum ProjectMapError {
    #[error("Expected 1–{MAX_PATHS} paths, got {0}.")]
    PathCount(usize),
    #[error(transparent)]
    Index(#[from] IndexError),
}

#[derive(Debug, Error)]
pub enum FileError {
    #[error("expected a Rust source file (.rs)")]
    Extension,
    #[error("could not read source: {0}")]
    Read(#[source] io::Error),
    #[error("source exceeds the project map limits ({} lines or {} bytes of line text)", SOURCE_LIMITS.max_items, SOURCE_LIMITS.max_bytes)]
    SourceLimit,
    #[error("could not index source: {0}")]
    Index(#[from] IndexError),
}

#[derive(Debug)]
pub struct FileMap {
    pub path: PathBuf,
    pub result: Result<Declarations, FileError>,
}

#[derive(Debug)]
pub struct Declarations {
    pub entries: Vec<Declaration>,
    pub has_syntax_errors: bool,
    pub truncated: bool,
}

/// Name location uses one-based lines and one-based UTF-8 byte columns.
#[derive(Debug)]
pub struct Declaration {
    pub line: usize,
    pub byte_column: usize,
    pub kind: SymbolKind,
    pub name: String,
}

impl fmt::Display for Declaration {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{}:{} {:?} {}",
            self.line, self.byte_column, self.kind, self.name
        )
    }
}

/// Validate the path count before reading. Preserve input and source order, including
/// per-file failures. All files share one declaration count and text budget.
pub fn build(workspace: &Workspace, paths: Vec<PathBuf>) -> Result<Vec<FileMap>, ProjectMapError> {
    if !(1..=MAX_PATHS).contains(&paths.len()) {
        return Err(ProjectMapError::PathCount(paths.len()));
    }
    let index = WorkspaceSymbols::open(workspace);
    let mut remaining = OutputLimits::default();
    let mut files = Vec::with_capacity(paths.len());
    for path in paths {
        let result = index_file(&index, &path, &mut remaining);
        files.push(FileMap { path, result });
    }
    Ok(files)
}

fn index_file(
    index: &WorkspaceSymbols,
    path: &Path,
    remaining: &mut OutputLimits,
) -> Result<Declarations, FileError> {
    let parsed = index.load(path).map_err(|error| match error {
        LoadError::Read(ReadError::Extension) => FileError::Extension,
        LoadError::Read(ReadError::Read(error)) => FileError::Read(error),
        LoadError::Read(ReadError::SourceLimit) => FileError::SourceLimit,
        LoadError::Index(error) => FileError::Index(error),
    })?;
    let update = parsed.update();
    let mut entries = Vec::new();
    for symbol in parsed.symbols().iter().take(remaining.max_items) {
        let position = symbol.name_range.start;
        let entry = Declaration {
            line: position.line + 1,
            byte_column: position.byte_column + 1,
            kind: symbol.kind,
            name: symbol.name.clone(),
        };
        // Include four spaces of indentation and the line terminator in the budget.
        let size = entry.to_string().len() + 5;
        if size > remaining.max_bytes {
            break;
        }
        remaining.max_bytes -= size;
        entries.push(entry);
    }
    remaining.max_items -= entries.len();
    Ok(Declarations {
        truncated: entries.len() < update.symbol_count,
        entries,
        has_syntax_errors: update.has_syntax_errors,
    })
}

#[cfg(test)]
mod tests {
    use std::fmt::Write as _;

    use super::*;

    #[test]
    fn repeated_paths_share_the_budget_but_keep_independent_results() {
        let dir = tempfile::tempdir().unwrap();
        let limit = OutputLimits::default().max_items;
        let mut source = String::new();
        for i in 0..limit - 1 {
            writeln!(source, "fn item_{i}() {{}}").unwrap();
        }
        std::fs::write(dir.path().join("lib.rs"), source).unwrap();
        let workspace = Workspace::new(dir.path()).unwrap();
        let files = build(&workspace, vec!["lib.rs".into(), "lib.rs".into()]).unwrap();
        let first = files[0].result.as_ref().unwrap();
        let second = files[1].result.as_ref().unwrap();
        assert!(!first.truncated);
        assert_eq!(first.entries.len(), limit - 1);
        assert!(second.truncated);
        assert_eq!(second.entries.len(), 1);
        assert_eq!(second.entries[0].name, "item_0");
    }
}
