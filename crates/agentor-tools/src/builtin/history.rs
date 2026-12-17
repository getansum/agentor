use std::io;

use agentor_model::ToolDefinition;
use serde::Deserialize;
use serde_json::Value;

use super::{decode, path_definition};

pub fn definitions(can_write: bool) -> serde_json::Result<Vec<ToolDefinition>> {
    let mut definitions = vec![path_definition(
        "file_history",
        "List recent recorded versions and change sets for a file.",
        &["path"],
    )];
    if can_write {
        definitions.push(path_definition(
            "file_undo",
            "Undo a recorded in-place text edit, preserving independent later changes.",
            &["path", "change_set"],
        ));
        definitions.push(path_definition(
            "file_redo",
            "Redo a previously recorded Undo of an in-place text edit.",
            &["path", "change_set"],
        ));
        definitions.push(path_definition("file_restore", "Restore a recorded version only if the current file still matches the supplied recorded version.", &["path", "current", "target"]));
    }
    serde_json::from_value(Value::Array(definitions))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReadHistory {
    path: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Reverse {
    pub path: String,
    pub change_set: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Restore {
    pub path: String,
    pub current: String,
    pub target: String,
}

pub enum Request {
    Read(String),
    Undo(Reverse),
    Redo(Reverse),
    Restore(Restore),
}

impl Request {
    pub fn handles(name: &str) -> bool {
        matches!(
            name,
            "file_history" | "file_undo" | "file_redo" | "file_restore"
        )
    }

    pub fn parse(name: &str, args: Value) -> io::Result<Self> {
        Ok(match name {
            "file_history" => Self::Read(decode::<ReadHistory>(args)?.path),
            "file_undo" => Self::Undo(decode(args)?),
            "file_redo" => Self::Redo(decode(args)?),
            "file_restore" => Self::Restore(decode(args)?),
            _ => return Err(io::Error::new(io::ErrorKind::InvalidInput, "unknown tool")),
        })
    }
}
