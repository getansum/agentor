use std::{error::Error, io, path::PathBuf};

use serde::Deserialize;
use serde_json::{Value, json};

use super::rust_source::{LoadError, ReadError, WorkspaceSymbols};

pub fn definitions() -> [Value; 2] {
    [
        json!({"name":"symbols", "description":"Find Rust declarations in a project file.", "parameters":{
            "type":"object", "required":["path"], "additionalProperties":false,
            "properties":{"path":{"type":"string"}, "name":{"type":"string"}}
        }}),
        json!({"name":"project_map","description":"Summarize declarations and syntax status from 1 to 8 explicit Rust files.","parameters":{
            "type":"object","required":["paths"],"additionalProperties":false,
            "properties":{"paths":{"type":"array","minItems":1,"maxItems":8,"items":{"type":"string"}}}
        }}),
    ]
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ProjectMapArgs {
    paths: Vec<PathBuf>,
}

pub fn project_map(index: &WorkspaceSymbols, args: Value) -> Result<Value, Box<dyn Error>> {
    let args: ProjectMapArgs = super::decode(args)?;
    if !(1..=8).contains(&args.paths.len()) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "project_map requires 1 to 8 Rust file paths",
        )
        .into());
    }
    let mut remaining = 48 * 1024;
    let mut results = Vec::new();
    let mut truncated = false;
    for path in args.paths {
        let result = match find_in_file(
            index,
            SymbolArgs {
                path: path.clone(),
                name: String::new(),
            },
        ) {
            Ok(result) => json!({"path":path,"result":result}),
            Err(error) => json!({"path":path,"error":error.to_string()}),
        };
        let size = result.to_string().len();
        if size > remaining {
            truncated = true;
            break;
        }
        remaining -= size;
        results.push(result);
    }
    Ok(json!({"files":results,"truncated":truncated}))
}

#[cfg(test)]
mod tests {
    use crate::Workspace;

    use super::*;
    use crate::builtin::rust_source::SOURCE_LIMITS;

    #[test]
    fn finds_rust_declarations_and_reports_one_based_positions() {
        let directory = tempfile::tempdir().unwrap();
        std::fs::write(
            directory.path().join("lib.rs"),
            "// comment\r\nfn selected() {}\r\nfn other() {}\r\n",
        )
        .unwrap();
        let workspace = Workspace::new(directory.path()).unwrap();
        let index = WorkspaceSymbols::open(&workspace);
        let result = find(&index, json!({"path":"lib.rs", "name":"select"})).unwrap();
        assert_eq!(
            result["symbols"],
            json!([{"name":"selected", "kind":"Function", "line":2, "byte_column":4}])
        );
        assert_eq!(result["truncated"], false);
    }

    #[test]
    fn preserves_source_read_error_kinds_and_messages() {
        let directory = tempfile::tempdir().unwrap();
        std::fs::write(directory.path().join("binary.rs"), b"\0").unwrap();
        std::fs::write(
            directory.path().join("oversized.rs"),
            "x".repeat(SOURCE_LIMITS.max_bytes + 1),
        )
        .unwrap();
        let workspace = Workspace::new(directory.path()).unwrap();
        let index = WorkspaceSymbols::open(&workspace);

        for (path, kind, message) in [
            (
                "wrong.txt",
                io::ErrorKind::InvalidInput,
                "expected a Rust source file",
            ),
            (
                "binary.rs",
                io::ErrorKind::InvalidData,
                "binary file (NUL byte)",
            ),
            (
                "oversized.rs",
                io::ErrorKind::InvalidData,
                "source exceeds symbol lookup limits",
            ),
        ] {
            let error = find(&index, json!({"path": path})).unwrap_err();
            assert_eq!(error.downcast_ref::<io::Error>().unwrap().kind(), kind);
            assert_eq!(error.to_string(), message);
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SymbolArgs {
    path: PathBuf,
    #[serde(default)]
    name: String,
}

pub fn find(index: &WorkspaceSymbols, args: Value) -> Result<Value, Box<dyn Error>> {
    find_in_file(index, super::decode(args)?)
}

fn find_in_file(index: &WorkspaceSymbols, args: SymbolArgs) -> Result<Value, Box<dyn Error>> {
    let parsed = index.load(&args.path).map_err(|error| -> Box<dyn Error> {
        match error {
            LoadError::Read(ReadError::Extension) => {
                io::Error::new(io::ErrorKind::InvalidInput, "expected a Rust source file").into()
            }
            LoadError::Read(ReadError::Read(error)) => error.into(),
            LoadError::Read(ReadError::SourceLimit) => io::Error::new(
                io::ErrorKind::InvalidData,
                "source exceeds symbol lookup limits",
            )
            .into(),
            LoadError::Index(error) => error.into(),
        }
    })?;

    let update = parsed.update();
    tracing::debug!(event = "symbol_source_loaded", path = %args.path.display(), declarations = update.symbol_count);
    let mut matches = parsed
        .symbols()
        .iter()
        .filter(|symbol| symbol.name.contains(&args.name));
    let symbols = matches
        .by_ref()
        .take(200)
        .map(|symbol| {
            json!({
                "name": symbol.name,
                "kind": format!("{:?}", symbol.kind),
                "line": symbol.name_range.start.line + 1,
                "byte_column": symbol.name_range.start.byte_column + 1,
            })
        })
        .collect::<Vec<_>>();
    Ok(
        json!({"symbols": symbols, "syntax_errors": update.has_syntax_errors, "truncated": matches.next().is_some()}),
    )
}
