//! Shared visual rows for painting the draft and moving its character cursor.
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

use super::fit;

struct Row {
    start: usize,
    text: String,
    indent: usize,
    prefix_bytes: usize,
}

impl Row {
    fn new(start: usize, prefix: &str) -> Self {
        Self {
            start,
            text: prefix.to_owned(),
            indent: prefix.width(),
            prefix_bytes: prefix.len(),
        }
    }
}

pub(crate) struct Layout {
    rows: Vec<Row>,
    row: usize,
    column: usize,
    width: usize,
}

impl Layout {
    pub(crate) fn new(prompt: &str, value: &str, cursor: usize, width: usize) -> Self {
        let prefix = fit(prompt, (width / 2).min(width.saturating_sub(2)));
        let continuation = if width >= 4 { "  " } else { "" };
        let mut rows = Vec::new();
        let mut line = Row::new(0, &prefix);
        let mut used = line.indent;
        let mut position = 0;
        let mut caret = None;
        for grapheme in value.graphemes(true) {
            let count = grapheme.chars().count();
            let text = match grapheme {
                "\n" => "",
                "\t" => " ",
                _ if grapheme.chars().any(char::is_control) => "�",
                _ if grapheme.width() > width => "�",
                _ => grapheme,
            };
            if used + text.width() > width && position > line.start {
                rows.push(line);
                line = Row::new(position, continuation);
                used = line.indent;
            }
            if caret.is_none() && cursor < position + count {
                caret = Some((rows.len(), used));
            }
            position += count;
            if grapheme == "\n" {
                rows.push(line);
                line = Row::new(position, continuation);
                used = line.indent;
            } else {
                line.text.push_str(text);
                used += text.width();
            }
        }
        let (row, column) = caret.unwrap_or((rows.len(), used));
        rows.push(line);
        Self {
            rows,
            row,
            column,
            width,
        }
    }

    /// A single row leaves the arrow keys available for history recall.
    pub(crate) fn adjacent(&self, down: bool) -> Option<usize> {
        let index = if down {
            self.row + 1
        } else {
            self.row.checked_sub(1)?
        };
        let target = self.rows.get(index)?;
        let mut remaining = self.column - self.rows[self.row].indent;
        let mut position = target.start;
        for g in target.text[target.prefix_bytes..].graphemes(true) {
            let next = position + g.chars().count();
            // The end of a soft-wrapped row belongs to the following row.
            if g.width() > remaining
                || self
                    .rows
                    .get(index + 1)
                    .is_some_and(|row| row.start == next)
            {
                break;
            }
            remaining -= g.width();
            position = next;
        }
        Some(position)
    }

    pub(super) fn visible(self, limit: usize) -> (Vec<String>, usize, u16) {
        let total = self.rows.len();
        let hint = total > limit && limit > 1;
        let visible = limit - usize::from(hint);
        let start = (self.row + 1).saturating_sub(visible);
        let mut rows: Vec<_> = self
            .rows
            .into_iter()
            .skip(start)
            .take(visible)
            .map(|row| row.text)
            .collect();
        if hint {
            rows.push(fit(
                &format!("  Draft · line {}/{total} · ↑/↓ to review", self.row + 1),
                self.width,
            ));
        }
        (rows, self.row - start, self.column.min(self.width) as u16)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reflow_keeps_wide_graphemes_and_the_cursor_together() {
        let narrow = Layout::new("> ", "12漢字3", 4, 7);
        assert_eq!(narrow.adjacent(false), Some(2));
        assert_eq!(
            narrow.visible(3),
            (vec!["> 12漢".into(), "  字3".into()], 1, 4)
        );
        assert_eq!(
            Layout::new("> ", "12漢字3", 4, 12).visible(3),
            (vec!["> 12漢字3".into()], 0, 8)
        );
    }

    #[test]
    fn arrows_reach_hidden_rows_and_preserve_explicit_breaks() {
        let value = "абвгдежз\n\n1234";
        let layout = |cursor| Layout::new("> ", value, cursor, 6);
        assert_eq!(layout(4).visible(5).0, ["> абвг", "  дежз", "  ", "  1234"]);
        assert_eq!(layout(4).adjacent(false), Some(0));
        assert_eq!(layout(8).adjacent(false), Some(3));
        assert_eq!(layout(8).adjacent(true), Some(9));
        assert_eq!(layout(14).visible(2).0[0], "  1234");
        assert_eq!(layout(0).visible(2).0[0], "> абвг");
    }
}
