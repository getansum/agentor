use std::io;

use crate::{EditViewLine, LineEdit};
use serde::Deserialize;
use serde_json::{Value, json};

use super::decode;

pub(super) fn definition() -> (&'static str, Value) {
    let label = json!({"type":"string", "pattern":"^[1-9][0-9]*#[0-9a-f]{32}$"});
    (
        "Replace inclusive, non-overlapping ranges of whole lines. Copy first and last labels from your latest read of the same path; labels are valid only while the file is unchanged. Set first and last to the same label for a single line. New text is literal: include any required line endings.",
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
