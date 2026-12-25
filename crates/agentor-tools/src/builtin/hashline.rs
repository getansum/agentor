use std::{io, ops::RangeInclusive};

use crate::{EditFile, EditViewLine, LineEdit, hashline::LABEL_HEX_LEN};
use serde::Deserialize;
use serde_json::{Value, json};

use super::decode;

/// Unchanged lines shown on each side of an edited range.
const CONTEXT_LINES: usize = 2;
const FRESH_LINES: usize = 60;
const FRESH_BYTES: usize = 4 * 1024;

pub(super) fn definition() -> (&'static str, Value) {
    let label =
        json!({"type":"string", "pattern":format!("^[1-9][0-9]*#[0-9a-f]{{{LABEL_HEX_LEN}}}$")});
    (
        "Replace inclusive, non-overlapping ranges of whole lines. Copy first and last labels from your latest read or edit of the same path; any change to the file replaces all its labels. The result carries fresh labels around the edited lines; read again for others. Set first and last to the same label for a single line. New text is literal: include any required line endings.",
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

/// Edited ranges of the new version with some context, in file order and merged where
/// they touch. The labels have already been checked by the edit.
fn edited_ranges(changes: &[Change]) -> Vec<RangeInclusive<usize>> {
    let number = |label: &str| label.split_once('#')?.0.parse::<usize>().ok();
    let mut edits: Vec<_> = changes
        .iter()
        .filter_map(|change| Some((number(&change.first)?, number(&change.last)?, &change.new)))
        .collect();
    edits.sort_unstable_by_key(|edit| edit.0);
    let (mut added, mut removed) = (0, 0);
    let mut ranges: Vec<RangeInclusive<usize>> = Vec::new();
    for (first, last, new) in edits {
        let start = first + added - removed;
        let end = start + new.split_inclusive('\n').count() + CONTEXT_LINES - 1;
        let start = start.saturating_sub(CONTEXT_LINES).max(1);
        added += new.matches('\n').count();
        removed += last - first + 1;
        match ranges.last_mut() {
            Some(range) if start <= range.end() + 1 => *range = *range.start()..=end,
            _ => ranges.push(start..=end),
        }
    }
    ranges
}

/// Labels for a follow-up edit nearby, within a fixed budget.
pub(super) fn fresh_lines(file: &mut EditFile, changes: &[Change]) -> io::Result<Vec<Value>> {
    let mut fresh = Vec::new();
    let mut bytes = FRESH_BYTES;
    for range in edited_ranges(changes) {
        if fresh.len() >= FRESH_LINES || bytes < 4 {
            break;
        }
        let page = file.page(
            *range.start(),
            *range.end(),
            0,
            FRESH_LINES - fresh.len(),
            bytes,
        )?;
        bytes -= page.lines.iter().map(|line| line.text.len()).sum::<usize>();
        fresh.extend(lines(page.lines));
    }
    Ok(fresh)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn edited_ranges_follow_the_new_numbering_and_merge() {
        let change = |first: usize, last: usize, new: &str| Change {
            first: format!("{first}#000000"),
            last: format!("{last}#000000"),
            new: new.into(),
        };
        // Three lines become one, so line 40 moves to 38.
        let changes = [change(40, 40, "x\ny\n"), change(10, 12, "z\n")];
        assert_eq!(edited_ranges(&changes), [8..=12, 36..=41]);
        // A deletion shows only its surroundings.
        assert_eq!(edited_ranges(&[change(1, 5, "")]).as_slice(), &[1..=2; 1]);
        let near = [change(1, 1, "a\n"), change(6, 6, "b\n")];
        assert_eq!(edited_ranges(&near).as_slice(), &[1..=8; 1]);
    }
}
