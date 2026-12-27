//! Measure chat blocks separately. The toolkit's default heading and table
//! renderers size to their contents rather than to the transcript column.
use super::{copy_button, model};
use gpui::{prelude::*, *};
use gpui_component::text::TextView;
use pulldown_cmark::{Alignment, Event, HeadingLevel, Parser, Tag, TagEnd};
use std::path::Path;

mod links;

pub(super) fn render(
    index: usize,
    source: &str,
    root: Option<&Path>,
    window: &mut Window,
    cx: &mut App,
) -> Div {
    let mut column = div()
        .w_full()
        .min_w_0()
        .flex()
        .flex_col()
        .whitespace_normal();
    let mut depth = 0;
    let mut first = true;
    let mut ordinal = 0;
    let source = links::normalize(source, root);
    let mut events = Parser::new_ext(&source, links::options()).into_offset_iter();
    while let Some((event, span)) = events.next() {
        match &event {
            Event::End(_) => {
                depth -= 1;
                continue;
            }
            Event::Start(_) => depth += 1,
            Event::Rule if depth == 0 => {
                column = column.child(div().my(px(12.)).h(px(1.)).bg(rgba(0xffffff20)));
                first = true;
                continue;
            }
            _ => continue,
        }
        if depth != 1 {
            continue;
        }
        let id = format!("md-{index}-{ordinal}");
        ordinal += 1;
        let mut block = div()
            .id(SharedString::from(id.clone()))
            .w_full()
            .min_w_0()
            .flex_shrink_0()
            .debug_selector({
                let id = id.clone();
                move || id.clone()
            });
        let gap = if first {
            0.
        } else if matches!(event, Event::Start(Tag::Heading { .. })) {
            19.
        } else {
            10.
        };
        first = false;
        block = block.mt(px(gap));
        match event {
            Event::Start(Tag::Heading { level, .. }) => {
                let (size, height) = match level {
                    HeadingLevel::H1 => (22., 30.),
                    HeadingLevel::H2 => (19., 27.),
                    HeadingLevel::H3 => (17., 24.),
                    _ => (15., 22.),
                };
                let title = Inline::read(&mut events, |part| {
                    matches!(part, Event::End(TagEnd::Heading(_)))
                });
                depth = 0;
                block = block
                    .text_size(px(size))
                    .line_height(px(height))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(rgb(0xe6e6e8))
                    .child(title.render(&source, format!("{id}-title"), window, cx));
            }
            Event::Start(Tag::Table(align)) => {
                let mut rows = Vec::new();
                while let Some((part, _)) = events.next() {
                    match part {
                        Event::End(TagEnd::Table) => break,
                        Event::Start(Tag::TableHead | Tag::TableRow) => rows.push(Vec::new()),
                        Event::Start(Tag::TableCell) => {
                            let cell = Inline::read(&mut events, |part| {
                                matches!(part, Event::End(TagEnd::TableCell))
                            });
                            if let Some(row) = rows.last_mut() {
                                row.push(cell);
                            }
                        }
                        _ => {}
                    }
                }
                depth = 0;
                block = block
                    .overflow_x_scroll()
                    .child(table(rows, &align, &source, &id, window, cx));
            }
            _ => {
                // Nested paragraphs share one TextView, so reserve the same
                // breathing room as between adjacent top-level paragraphs.
                if matches!(event, Event::Start(Tag::List(_) | Tag::BlockQuote(_))) {
                    block = block.py(px(5.));
                }
                let text = model::markdown(&source[span]);
                block = block.child(
                    TextView::markdown(SharedString::from(format!("{id}-body")), text, window, cx)
                        .w_full()
                        .min_w_0()
                        .h_auto()
                        .selectable(true)
                        .code_block_actions(|block, _, _| copy_button("Copy code", block.code())),
                );
            }
        }
        column = column.child(block);
    }
    column
}

/// Headings and table cells normally use plain text for predictable layout.
/// Use the same Markdown link renderer as body text when an inline link is present.
#[derive(Default)]
struct Inline {
    plain: String,
    range: Option<std::ops::Range<usize>>,
    linked: bool,
}

impl Inline {
    fn read<'a>(
        events: &mut impl Iterator<Item = (Event<'a>, std::ops::Range<usize>)>,
        end: impl Fn(&Event<'_>) -> bool,
    ) -> Self {
        let mut inline = Self::default();
        for (event, span) in events {
            if end(&event) {
                break;
            }
            let range = inline.range.get_or_insert(span.clone());
            range.start = range.start.min(span.start);
            range.end = range.end.max(span.end);
            match event {
                Event::Start(Tag::Link { .. }) => inline.linked = true,
                Event::Text(s) | Event::Code(s) | Event::InlineHtml(s) => inline.plain.push_str(&s),
                Event::HardBreak | Event::SoftBreak => inline.plain.push(' '),
                _ => {}
            }
        }
        inline
    }

    fn render(self, source: &str, id: String, window: &mut Window, cx: &mut App) -> AnyElement {
        if let Some(range) = self.range.filter(|_| self.linked) {
            TextView::markdown(SharedString::from(id), source[range].to_owned(), window, cx)
                .w_full()
                .min_w_0()
                .h_auto()
                .into_any_element()
        } else {
            self.plain.into_any_element()
        }
    }
}

fn table(
    rows: Vec<Vec<Inline>>,
    align: &[Alignment],
    source: &str,
    id: &str,
    window: &mut Window,
    cx: &mut App,
) -> Div {
    let mut weights = vec![10usize; align.len()];
    for row in &rows {
        for (cell, width) in row.iter().zip(&mut weights) {
            *width = (*width).max(cell.plain.chars().take(36).count());
        }
    }
    let total = weights.iter().sum::<usize>().max(1) as f32;
    let mut grid = div()
        .w_full()
        .min_w(px(align.len() as f32 * 112.))
        .rounded(px(7.))
        .overflow_hidden()
        .text_size(px(13.))
        .line_height(px(19.))
        .bg(rgba(0xffffff05));
    for (i, row) in rows.into_iter().enumerate() {
        let mut line = div()
            .flex()
            .w_full()
            .when(i == 0, |s| {
                s.bg(rgba(0xffffff0e)).font_weight(FontWeight::SEMIBOLD)
            })
            .when(i > 0, |s| s.border_t_1().border_color(rgba(0xffffff12)));
        for (j, ((text, width), alignment)) in row.into_iter().zip(&weights).zip(align).enumerate()
        {
            line = line.child(
                div()
                    .w(relative(
                        0.55 / align.len() as f32 + 0.45 * *width as f32 / total,
                    ))
                    .min_w_0()
                    .px(px(9.))
                    .py(px(6.))
                    .whitespace_normal()
                    .when(j > 0, |s| s.border_l_1().border_color(rgba(0xffffff10)))
                    .when(*alignment == Alignment::Right, |s| s.text_right())
                    .when(*alignment == Alignment::Center, |s| s.text_center())
                    .child(text.render(source, format!("{id}-cell-{i}-{j}"), window, cx)),
            );
        }
        grid = grid.child(line);
    }
    grid
}
