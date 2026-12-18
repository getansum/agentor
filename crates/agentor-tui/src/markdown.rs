//! Lay out CommonMark as terminal rows. Only this module adds styling escapes.

use std::{borrow::Cow, fmt::Write as _};

use crossterm::style::{Attribute, SetAttribute};
use pulldown_cmark::{CodeBlockKind, Event, LinkType, Options, Parser, Tag, TagEnd};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

pub(crate) fn render(source: &str, width: usize) -> Vec<String> {
    preview(source, width, 0).rows
}

#[derive(Default)]
pub(crate) struct Preview {
    pub rows: Vec<String>,
    // Source byte offsets survive reflow when the terminal width changes.
    breaks: Vec<(usize, usize)>,
}

impl Preview {
    pub fn overflow(&self, available: usize) -> Option<(usize, usize)> {
        let excess = self.rows.len().saturating_sub(available);
        if excess == 0 {
            return None;
        }
        self.breaks
            .iter()
            .copied()
            .find(|&(_, rows)| rows >= excess)
            .or_else(|| self.breaks.last().copied())
    }
}

pub(crate) fn preview(source: &str, width: usize, committed: usize) -> Preview {
    let mut layout = Layout {
        width: width.max(1),
        ..Layout::default()
    };
    let options =
        Options::ENABLE_TABLES | Options::ENABLE_STRIKETHROUGH | Options::ENABLE_TASKLISTS;
    let mut table = false;
    // Replay the prefix for Markdown context (nested lists, fences, styles),
    // but start a fresh terminal line at the scrollback boundary.
    let mut skip = (committed == 0).then_some(0);
    for (event, range) in Parser::new_ext(source, options).into_offset_iter() {
        if !table && !matches!(event, Event::End(_)) {
            if skip.is_none() && range.start >= committed {
                layout.flush_line();
                skip = Some(layout.lines.len());
            } else if range.start > committed && layout.line.is_empty() {
                layout.breaks.push((range.start, layout.lines.len()));
            }
        }
        let table_end = matches!(event, Event::End(TagEnd::Table));
        if matches!(event, Event::Start(Tag::Table(_))) {
            table = true;
        } else if matches!(event, Event::Start(Tag::TableRow)) {
            layout.table.offsets.push(range.start);
        } else if table_end {
            table = false;
        }
        let raw = &source[range.clone()];
        let mapped = match &event {
            Event::Text(text) if raw == text.as_ref() => Some((text.as_ref(), range.start, false)),
            Event::Code(text) => raw
                .find(text.as_ref())
                .map(|start| (text.as_ref(), range.start + start, true)),
            _ => None,
        };
        if !table && let Some((text, start, inline)) = mapped {
            if inline {
                layout.styles.push(Attribute::Reverse);
            }
            let write = if inline {
                Layout::write_text
            } else {
                Layout::text
            };
            if skip.is_none() && (start..start + text.len()).contains(&committed) {
                let (before, after) = text.split_at(committed - start);
                write(&mut layout, before);
                layout.flush_line();
                skip = Some(layout.lines.len());
                layout.source_offset = Some(committed);
                write(&mut layout, after);
            } else {
                layout.source_offset = Some(start);
                write(&mut layout, text);
            }
            layout.source_offset = None;
            if inline {
                layout.styles.pop();
            }
            continue;
        }
        layout.event(event);
        if table_end && skip.is_none() {
            skip = layout
                .breaks
                .iter()
                .find(|&&(offset, _)| offset == committed)
                .map(|&(_, row)| row);
        }
    }
    layout.flush_line();
    let total = layout.lines.len();
    let skip = skip.unwrap_or(total);
    layout.breaks.retain_mut(|(byte, rows)| {
        if *byte <= committed || *rows <= skip || *rows >= total {
            return false;
        }
        *rows -= skip;
        true
    });
    Preview {
        rows: layout.lines.split_off(skip),
        breaks: layout.breaks,
    }
}

#[derive(Default)]
struct Layout<'a> {
    source_offset: Option<usize>,
    breaks: Vec<(usize, usize)>,
    width: usize,
    lines: Vec<String>,
    line: String,
    columns: usize,
    styles: Vec<Attribute>,
    lists: Vec<Option<u64>>,
    item: bool,
    quotes: usize,
    code: bool,
    gap: bool,
    table: Table,
    links: Vec<Option<pulldown_cmark::CowStr<'a>>>,
}

impl<'a> Layout<'a> {
    fn wrap(&mut self) {
        self.flush_line();
        if let Some(byte) = self.source_offset {
            self.breaks.push((byte, self.lines.len()));
        }
    }

    fn event(&mut self, event: Event<'a>) {
        match event {
            Event::Start(tag) => self.start(tag),
            Event::End(tag) => self.end(tag),
            Event::Text(text) | Event::Html(text) | Event::InlineHtml(text) => self.text(&text),
            Event::Code(text) => {
                self.styles.push(Attribute::Reverse);
                self.write_text(&text);
                self.styles.pop();
            }
            Event::SoftBreak => self.text(" "),
            Event::HardBreak => self.flush_line(),
            Event::Rule => {
                self.block();
                self.text(&"─".repeat(self.width.min(32)));
                self.block();
            }
            Event::TaskListMarker(done) => self.text(if done { "[x] " } else { "[ ] " }),
            Event::FootnoteReference(text) | Event::InlineMath(text) | Event::DisplayMath(text) => {
                self.text(&text);
            }
        }
    }

    fn start(&mut self, tag: Tag<'a>) {
        match tag {
            Tag::Heading { .. } => {
                self.block();
                self.styles.push(Attribute::Bold);
            }
            Tag::BlockQuote(_) => {
                self.block();
                self.quotes += 1;
            }
            Tag::CodeBlock(kind) => {
                self.block();
                if let CodeBlockKind::Fenced(info) = kind
                    && let Some(language) = info.split_whitespace().next()
                {
                    self.styles.push(Attribute::Bold);
                    self.text(language);
                    self.styles.pop();
                    self.flush_line();
                }
                self.code = true;
            }
            Tag::List(start) => {
                self.flush_line();
                self.lists.push(start);
            }
            Tag::Item => {
                self.flush_line();
                self.item = false;
                let marker = if let Some(Some(number)) = self.lists.last_mut() {
                    let marker = format!("{number}. ");
                    *number = number.saturating_add(1);
                    marker
                } else {
                    "• ".to_owned()
                };
                self.text(&format!(
                    "{}{marker}",
                    "  ".repeat(self.lists.len().saturating_sub(1))
                ));
                self.item = true;
            }
            Tag::Emphasis => self.styles.push(Attribute::Italic),
            Tag::Strong | Tag::TableHead => self.styles.push(Attribute::Bold),
            Tag::Strikethrough => self.styles.push(Attribute::CrossedOut),
            Tag::Link {
                link_type,
                dest_url,
                ..
            } => {
                self.links.push(
                    (!matches!(link_type, LinkType::Autolink | LinkType::Email))
                        .then_some(dest_url),
                );
                self.styles.push(Attribute::Underlined);
            }
            Tag::Image { dest_url, .. } => {
                self.links.push(Some(dest_url));
                self.styles.push(Attribute::Underlined);
            }
            Tag::Table(_) => {
                self.block();
                if std::mem::take(&mut self.gap) {
                    self.lines.push(String::new());
                }
            }
            Tag::TableCell => {
                self.table.cell_start = self.lines.len();
            }
            _ => {}
        }
    }

    fn end(&mut self, tag: TagEnd) {
        match tag {
            TagEnd::Heading(_) => {
                self.styles.pop();
                self.block();
            }
            TagEnd::Paragraph if self.lists.is_empty() => self.block(),
            TagEnd::Paragraph | TagEnd::Item => self.flush_line(),
            TagEnd::BlockQuote(_) => {
                self.block();
                self.quotes -= 1;
            }
            TagEnd::CodeBlock => {
                self.block();
                self.code = false;
            }
            TagEnd::List(_) => {
                self.lists.pop();
                self.item = !self.lists.is_empty();
                if !self.item {
                    self.block();
                }
            }
            TagEnd::Emphasis | TagEnd::Strong | TagEnd::Strikethrough => {
                self.styles.pop();
            }
            TagEnd::Link | TagEnd::Image => {
                self.styles.pop();
                if let Some(destination) =
                    self.links.pop().flatten().filter(|dest| !dest.is_empty())
                {
                    self.text(" (");
                    self.text(&destination);
                    self.text(")");
                }
            }
            TagEnd::TableHead | TagEnd::TableRow => {
                if matches!(tag, TagEnd::TableHead) {
                    self.styles.pop();
                }
                self.table.rows.push(std::mem::take(&mut self.table.row));
            }
            TagEnd::TableCell => {
                let columns = self.columns;
                self.flush_line();
                if self.lines.len() == self.table.cell_start + 1 {
                    let cell = self.lines.pop().unwrap_or_default();
                    self.table.row.push((cell, columns));
                } else {
                    let cell = self.lines.split_off(self.table.cell_start).join("\n");
                    let width = if cell.is_empty() { 0 } else { self.width + 1 };
                    self.table.row.push((cell, width));
                }
            }
            TagEnd::Table => {
                let table = std::mem::take(&mut self.table);
                self.render_table(table);
                self.block();
            }
            _ => {}
        }
    }

    fn block(&mut self) {
        self.flush_line();
        self.gap = !self.lines.is_empty();
    }

    fn flush_line(&mut self) {
        if !self.line.is_empty() {
            self.lines.push(std::mem::take(&mut self.line));
        }
        self.columns = 0;
    }

    fn text(&mut self, text: &str) {
        if self.code || !text.contains(' ') {
            self.write_text(text);
            return;
        }
        for chunk in text.split_word_bounds() {
            let width = chunk.width();
            if chunk.chars().any(char::is_alphanumeric)
                && width < self.width
                && self.columns + width > self.width
            {
                self.wrap();
            }
            self.write_text(chunk);
        }
    }

    fn write_text(&mut self, text: &str) {
        let mut run = String::new();
        for grapheme in text.graphemes(true) {
            if matches!(grapheme, "\n" | "\r\n") {
                self.push_run(&run);
                run.clear();
                if self.code && self.line.is_empty() {
                    self.lines.push(String::new());
                }
                if let Some(offset) = &mut self.source_offset {
                    *offset += grapheme.len();
                }
                self.wrap();
                continue;
            }
            let safe = if grapheme == "\t" {
                Cow::Borrowed("    ")
            } else if grapheme.chars().any(char::is_control) {
                let mut escaped = String::new();
                for ch in grapheme.chars() {
                    if ch.is_control() {
                        escaped.extend(ch.escape_debug());
                    } else {
                        escaped.push(ch);
                    }
                }
                Cow::Owned(escaped)
            } else {
                Cow::Borrowed(grapheme)
            };
            let width = safe.width();
            if self.columns + width > self.width && self.columns > 0 {
                self.push_run(&run);
                run.clear();
                self.wrap();
            }
            if self.columns == 0 {
                self.prefix(if width > self.width { 1 } else { width });
            }
            // Expanded control characters and tabs may exceed a tiny viewport.
            if width > self.width {
                run.push('�');
                self.columns += 1;
            } else {
                run.push_str(&safe);
                self.columns += width;
            }
            if let Some(offset) = &mut self.source_offset {
                *offset += grapheme.len();
            }
        }
        self.push_run(&run);
    }

    fn prefix(&mut self, next: usize) {
        if std::mem::take(&mut self.gap) {
            self.lines.push(String::new());
        }
        let prefix = format!(
            "{}{}",
            "│ ".repeat(self.quotes),
            if self.code {
                "    ".to_owned()
            } else if self.item {
                "  ".repeat(self.lists.len())
            } else {
                String::new()
            }
        );
        if prefix.width() + next <= self.width {
            self.columns += prefix.width();
            self.line.push_str(&prefix);
        }
    }

    fn render_table(&mut self, table: Table) {
        let mut widths = Vec::new();
        for row in &table.rows {
            widths.resize(widths.len().max(row.len()), 0);
            for ((_, size), width) in row.iter().zip(&mut widths) {
                *width = (*width).max(*size);
            }
        }
        if widths.iter().sum::<usize>() + widths.len().saturating_sub(1) * 3 <= self.width {
            for (index, row) in table.rows.into_iter().enumerate() {
                if index > 0 {
                    self.breaks
                        .push((table.offsets[index - 1], self.lines.len()));
                }
                let mut line = String::new();
                for (index, (cell, size)) in row.into_iter().enumerate() {
                    if index > 0 {
                        line.push_str(" │ ");
                    }
                    line.push_str(&cell);
                    if index + 1 < widths.len() {
                        line.push_str(&" ".repeat(widths[index] - size));
                    }
                }
                self.lines.push(line);
            }
        } else {
            for (index, row) in table.rows.into_iter().enumerate() {
                if index > 0 {
                    self.breaks
                        .push((table.offsets[index - 1], self.lines.len()));
                    self.lines.push(String::new());
                }
                for (cell, _) in row {
                    self.lines.extend(cell.split('\n').map(str::to_owned));
                }
            }
        }
    }

    fn push_run(&mut self, text: &str) {
        if text.is_empty() {
            return;
        }
        if self.styles.is_empty() {
            self.line.push_str(text);
        } else {
            for style in &self.styles {
                let _ = write!(self.line, "{}", SetAttribute(*style));
            }
            let _ = write!(self.line, "{text}{}", SetAttribute(Attribute::Reset));
        }
    }
}

#[derive(Default)]
struct Table {
    offsets: Vec<usize>,
    cell_start: usize,
    row: Vec<(String, usize)>,
    rows: Vec<Vec<(String, usize)>>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_markdown_without_executing_model_supplied_controls() {
        let source = "# Result\n\n3. **Done** with `cargo test`\n4. [Docs](https://example.org)\n\n```rust\nlet x = \"\x1b[2J\";\n```";
        let output = render(source, 80).join("\n");
        assert!(output.contains("\x1b[1mResult\x1b[0m"));
        assert!(output.contains("3. \x1b[1mDone\x1b[0m"));
        assert!(output.contains("\x1b[7mcargo test\x1b[0m"));
        assert!(output.contains("(https://example.org)"));
        assert!(output.contains("    let x = \"\\u{1b}[2J\";"));
        assert!(!output.contains("\x1b[2J"));
        assert!(!output.contains("```"));
    }

    #[test]
    fn aligns_columns_after_an_intro_and_wraps_in_narrow_terminals() {
        let source =
            "Summary\n\n| Name | Result |\n| --- | --- |\n| 長 | Done |\n| fix | Pending |";
        let rendered = render(source, 40);
        assert_eq!(rendered[0], "Summary");
        assert_eq!(rendered[1], "");
        assert_eq!(rendered[3], "長   │ Done");
        assert_eq!(rendered[4], "fix  │ Pending");
        let narrow = render(source, 5);
        assert!(narrow.iter().any(|line| line == "Pendi"));
        assert!(narrow.iter().any(|line| line == "ng"));
    }
}
