use std::{
    error::Error,
    io::{self, Read},
    path::PathBuf,
};

use crate::Workspace;
use agentor_index::{
    DocumentChanges, LanguageServer, OneOf, Position, Query, TextEdit, WorkspaceEdit,
};
use agentor_model::ToolDefinition;
use serde::Deserialize;
use serde_json::{Value, json};

pub(super) const MAX_SOURCE: usize = 512 * 1024;

pub(super) fn rename_definition() -> serde_json::Result<ToolDefinition> {
    serde_json::from_value(
        json!({"name":"apply_rename_symbol","description":"Perform a checked language-server rename. First use rename_symbol to discover paths, then read each file completely for edit. Supply a snapshot for every LSP target.","parameters":{
            "type":"object","required":["path","language","line","character","new_name","bases"],"additionalProperties":false,
            "properties":{"path":{"type":"string"},"language":{"type":"string"},"line":{"type":"integer","minimum":0},
                "character":{"type":"integer","minimum":0},"new_name":{"type":"string"},"bases":{"type":"array","minItems":1,"maxItems":8,
                "items":{"type":"object","required":["path","snapshot_id"],"additionalProperties":false,
                "properties":{"path":{"type":"string"},"snapshot_id":{"type":"string"}}}}}
        }}),
    )
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Base {
    path: String,
    snapshot_id: String,
}

pub(super) async fn rename(
    server: &mut LanguageServer,
    workspace: &Workspace,
    snapshots: &mut super::files::Snapshots,
    arguments: serde_json::Map<String, Value>,
) -> Result<(Vec<super::files::FileMutation>, Value), Box<dyn Error>> {
    let mut arguments = arguments;
    let bases: Vec<Base> = serde_json::from_value(
        arguments
            .remove("bases")
            .ok_or_else(|| invalid("missing rename snapshots"))?,
    )?;
    let bases = bases
        .into_iter()
        .map(|base| (base.path, base.snapshot_id))
        .collect::<Vec<_>>();
    if !(1..=8).contains(&bases.len()) {
        return Err(invalid("provide 1–8 rename snapshots").into());
    }
    let result = invoke(server, workspace, "rename_symbol", Value::Object(arguments)).await?;
    let edit: WorkspaceEdit =
        serde_json::from_value(result.get("result").cloned().unwrap_or(Value::Null))?;
    snapshots.apply_structural_edits(workspace, file_edits(edit)?, bases)
}

pub(super) struct FileEdits {
    pub(super) path: PathBuf,
    edits: Vec<TextEdit>,
}

fn file_edits(edit: WorkspaceEdit) -> io::Result<Vec<FileEdits>> {
    if edit.change_annotations.is_some()
        || edit.changes.is_some() && edit.document_changes.is_some()
    {
        return Err(invalid("ambiguous or annotated rename plan"));
    }
    let mut files = Vec::new();
    if let Some(changes) = edit.changes {
        for (uri, edits) in changes {
            let path = uri
                .to_file_path()
                .map_err(|()| invalid("rename target is not a local file"))?;
            files.push(FileEdits { path, edits });
        }
    }
    if let Some(changes) = edit.document_changes {
        let DocumentChanges::Edits(changes) = changes else {
            return Err(invalid("rename plan contains filesystem operations"));
        };
        for change in changes {
            let path = change
                .text_document
                .uri
                .to_file_path()
                .map_err(|()| invalid("rename target is not a local file"))?;
            let edits = change
                .edits
                .into_iter()
                .map(|edit| match edit {
                    OneOf::Left(edit) => Ok(edit),
                    OneOf::Right(_) => Err(invalid("rename edit requires an annotation")),
                })
                .collect::<io::Result<_>>()?;
            files.push(FileEdits { path, edits });
        }
    }
    files.sort_unstable_by(|left, right| left.path.cmp(&right.path));
    Ok(files)
}

impl FileEdits {
    pub(super) fn apply(&self, source: &str) -> io::Result<String> {
        let mut offsets = vec![0];
        offsets.extend(source.match_indices('\n').map(|(offset, _)| offset + 1));
        let mut edits = self
            .edits
            .iter()
            .map(|edit| {
                let start = byte_offset(source, &offsets, edit.range.start)?;
                let end = byte_offset(source, &offsets, edit.range.end)?;
                if start > end {
                    return Err(invalid("reversed rename range"));
                }
                Ok((start, end, edit.new_text.as_str()))
            })
            .collect::<io::Result<Vec<_>>>()?;
        edits.sort_by_key(|&(start, _, _)| start);
        let mut result = String::with_capacity(source.len());
        let mut cursor = 0;
        for (start, end, replacement) in edits {
            if start < cursor {
                return Err(invalid("overlapping rename ranges"));
            }
            result.push_str(&source[cursor..start]);
            result.push_str(replacement);
            cursor = end;
        }
        result.push_str(&source[cursor..]);
        Ok(result)
    }
}

fn byte_offset(source: &str, lines: &[usize], position: Position) -> io::Result<usize> {
    let index = position.line as usize;
    let start = *lines
        .get(index)
        .ok_or_else(|| invalid("rename line is outside the snapshot"))?;
    let end = lines.get(index + 1).copied().unwrap_or(source.len());
    let line = &source[start..end];
    let line = line
        .strip_suffix("\r\n")
        .or_else(|| line.strip_suffix('\n'))
        .unwrap_or(line);
    let mut units = 0;
    for (offset, character) in line.char_indices() {
        if units == position.character as usize {
            return Ok(start + offset);
        }
        units += character.len_utf16();
        if units > position.character as usize {
            break;
        }
    }
    if units == position.character as usize {
        return Ok(start + line.len());
    }
    Err(invalid(
        "rename character is outside the line or splits a UTF-16 pair",
    ))
}

fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}

pub(super) fn definitions() -> serde_json::Result<Vec<ToolDefinition>> {
    let position = |name, description| {
        json!({"name":name,"description":description,"parameters":{
            "type":"object","required":["path","language","line","character"],"additionalProperties":false,
            "properties":{"path":{"type":"string"},"language":{"type":"string"},
                "line":{"type":"integer","minimum":0},"character":{"type":"integer","minimum":0}}
        }})
    };
    serde_json::from_value(json!([
        position(
            "definitions",
            "Find definitions via the configured language server. Use zero-based line and UTF-16 character indices."
        ),
        position(
            "references",
            "Find references via the configured language server. Use zero-based line and UTF-16 character indices."
        ),
        super::path_definition(
            "diagnostics",
            "Get diagnostics published by the configured language server for a file.",
            &["path", "language"]
        ),
        {"name":"rename_symbol","description":"Preview a language-server rename without writing. Use apply_rename_symbol to apply it with checked snapshots.","parameters":{
            "type":"object","required":["path","language","line","character","new_name"],"additionalProperties":false,
            "properties":{"path":{"type":"string"},"language":{"type":"string"},"line":{"type":"integer","minimum":0},
                "character":{"type":"integer","minimum":0},"new_name":{"type":"string"}}
        }}
    ]))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Args {
    path: PathBuf,
    language: String,
    line: Option<u32>,
    character: Option<u32>,
    new_name: Option<String>,
}

pub(super) async fn invoke(
    server: &mut LanguageServer,
    workspace: &Workspace,
    name: &str,
    args: Value,
) -> Result<Value, Box<dyn Error>> {
    let args: Args = super::decode(args)?;
    let query = match (name, args.line, args.character, args.new_name) {
        ("definitions", Some(line), Some(character), None) => {
            Query::Definition(Position::new(line, character))
        }
        ("references", Some(line), Some(character), None) => {
            Query::References(Position::new(line, character))
        }
        ("diagnostics", None, None, None) => Query::Diagnostics,
        ("rename_symbol", Some(line), Some(character), Some(new_name))
            if !new_name.trim().is_empty() =>
        {
            Query::Rename {
                position: Position::new(line, character),
                new_name,
            }
        }
        _ => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid language server position",
            )
            .into());
        }
    };
    let path = workspace.resolve_file(&args.path)?;
    let mut text = String::new();
    std::fs::File::open(&path)?
        .take(MAX_SOURCE as u64 + 1)
        .read_to_string(&mut text)?;
    if text.len() > MAX_SOURCE || text.contains('\0') {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "language server input requires a UTF-8 text file up to 512 KiB",
        )
        .into());
    }
    Ok(json!({"result":server.query(&path, args.language, text, query).await?}))
}
