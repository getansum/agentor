use std::io;

use crate::{EditViewLine, Hashline, HashlineEditMode, HashlineReplacement, LineEdit};
use serde::Deserialize;
use serde_json::{Value, json};

use super::decode;

pub(super) fn definition() -> (&'static str, Value) {
    let label = json!({"type":"string", "pattern":"^[1-9][0-9]*#[0-9a-f]{32}$"});
    (
        "Replace inclusive, non-overlapping ranges of whole lines. Copy first and last labels from the latest ordinary read (edit_ready:true) of the same path in this turn, or pass the explicit snapshot_id from read with for_edit:true. Set first and last to the same label for a single line. New text is literal: include any required line endings.",
        json!({"type":"object", "required":["first","last","new"], "additionalProperties":false,
            "properties":{"first":label, "last":label, "new":{"type":"string"}}}),
    )
}

pub(super) fn lines(lines: Vec<EditViewLine>) -> Vec<Value> {
    lines
        .into_iter()
        .map(|line| {
            let mut output = json!({"label":line.label.to_string(), "text":line.text});
            if line.truncated {
                output["truncated"] = json!(true);
            }
            output
        })
        .collect()
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Change {
    first: String,
    last: String,
    new: String,
}

pub(super) fn decode_changes(changes: Vec<Value>) -> io::Result<Vec<Change>> {
    changes.into_iter().map(decode).collect()
}

pub(super) fn line_edits(changes: &[Change]) -> Vec<LineEdit<'_>> {
    changes
        .iter()
        .map(|change| LineEdit {
            first: &change.first,
            last: &change.last,
            new: &change.new,
        })
        .collect()
}

pub(super) fn resolve_changes<'a>(
    text: &str,
    changes: &'a [Change],
) -> io::Result<Vec<HashlineReplacement<'a>>> {
    let index = Hashline::new(text);
    changes
        .iter()
        .enumerate()
        .map(|(position, change)| {
            let resolve = |label, side| {
                index.resolve_label(label).ok_or_else(|| {
                    io::Error::new(io::ErrorKind::InvalidInput,
                        format!("invalid {side} label in edit {position}; copy labels from the specified snapshot"))
                })
            };
            Ok(HashlineReplacement {
                first: resolve(&change.first, "first")?,
                last: resolve(&change.last, "last")?,
                new: &change.new,
            })
        })
        .collect()
}

pub(super) fn merge_mode(max_bytes: usize) -> HashlineEditMode {
    HashlineEditMode::AutoMerge { max_bytes }
}
