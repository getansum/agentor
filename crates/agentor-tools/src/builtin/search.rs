use std::{error::Error, path::PathBuf};

use serde::Deserialize;
use serde_json::{Value, json};

use crate::{GrepOptions, SearchOptions, Workspace};

use super::{Tool, decode};

pub(super) fn definitions() -> [Value; 2] {
    [
        json!({"name":Tool::Glob.name(), "description":"Find project files by path pattern.", "parameters":{
            "type":"object", "required":["pattern"], "additionalProperties":false,
            "properties":{"pattern":{"type":"string"}, "directory":{"type":"string"}}
        }}),
        json!({"name":Tool::Grep.name(), "description":"Search project files for matching text lines.", "parameters":{
            "type":"object", "required":["pattern"], "additionalProperties":false,
            "properties":{"pattern":{"type":"string"}, "literal":{"type":"boolean"}, "include":{"type":"string"},
                "directory":{"type":"string"}, "case_insensitive":{"type":"boolean"},
                "context":{"type":"integer","minimum":0}}
        }}),
    ]
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GlobArgs {
    pattern: String,
    #[serde(default)]
    directory: PathBuf,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GrepArgs {
    pattern: String,
    include: Option<String>,
    #[serde(default)]
    literal: bool,
    #[serde(default)]
    directory: PathBuf,
    #[serde(default)]
    case_insensitive: bool,
    #[serde(default)]
    context: usize,
}

pub(super) fn glob(workspace: &Workspace, args: Value) -> Result<Value, Box<dyn Error>> {
    let args: GlobArgs = decode(args)?;
    let result = workspace.glob(
        &args.pattern,
        SearchOptions {
            directory: args.directory,
            ..SearchOptions::default()
        },
    )?;
    tracing::debug!(
        event = "glob_completed",
        matches = result.items.len(),
        truncated = result.truncated
    );
    let paths = result
        .items
        .iter()
        .map(|path| path.to_string_lossy())
        .collect::<Vec<_>>();
    Ok(json!({"paths": paths, "truncated": result.truncated}))
}

pub(super) fn grep(workspace: &Workspace, args: Value) -> Result<Value, Box<dyn Error>> {
    let args: GrepArgs = decode(args)?;
    let result = workspace.grep(
        &args.pattern,
        GrepOptions {
            include: args.include,
            literal: args.literal,
            case_insensitive: args.case_insensitive,
            context: args.context,
            search: SearchOptions {
                directory: args.directory,
                ..SearchOptions::default()
            },
        },
    )?;
    tracing::debug!(
        event = "grep_completed",
        matches = result.items.len(),
        truncated = result.truncated
    );
    let lines = result
        .items
        .iter()
        .map(|item| {
            json!({
                "path": item.path.to_string_lossy(), "number": item.line.number,
                "text": item.line.text, "byte_offset": item.line.byte_offset,
                "matched": item.matched, "truncated": item.line.truncated
            })
        })
        .collect::<Vec<_>>();
    Ok(json!({"lines": lines, "truncated": result.truncated}))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn large_context_preserves_the_match_and_reports_omitted_lines() {
        let dir = tempfile::tempdir().unwrap();
        let workspace = Workspace::new(dir.path()).unwrap();
        std::fs::write(
            dir.path().join("input"),
            format!("{}hit\n{}", "x\n".repeat(300), "y\n".repeat(25)),
        )
        .unwrap();
        let result = grep(&workspace, json!({"pattern":"hit","context":25})).unwrap();
        assert_eq!(result["lines"].as_array().unwrap().len(), 51);
        assert_eq!(result["lines"][25]["matched"], true);
        assert_eq!(result["truncated"], false);
        let result = grep(&workspace, json!({"pattern":"hit","context":usize::MAX})).unwrap();
        assert_eq!(result["truncated"], true);
        assert!(
            result["lines"]
                .as_array()
                .unwrap()
                .iter()
                .any(|l| l["matched"] == true && l["number"] == 301)
        );
    }
}
