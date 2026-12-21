//! Measure chat blocks separately. The toolkit's default heading and table
//! renderers size to their contents rather than to the transcript column.
use super::{copy_button, model};
use gpui::{prelude::*, *};
use gpui_component::text::TextView;
use pulldown_cmark::{Alignment, Event, HeadingLevel, Options, Parser, Tag, TagEnd};

pub(super) fn render(
    index: usize,
    source: &SharedString,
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
    let mut events = Parser::new_ext(
        source,
        Options::ENABLE_TABLES | Options::ENABLE_STRIKETHROUGH,
    )
    .into_offset_iter();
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
        let start = span.start;
        let id = format!("md-{index}-{ordinal}");
        ordinal += 1;
        let mut block = div()
            .id(SharedString::from(id.clone()))
            .w_full()
            .min_w_0()
            .flex_shrink_0()
            .debug_selector(move || id.clone());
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
                let mut title = String::new();
                for (part, _) in events.by_ref() {
                    if matches!(part, Event::End(TagEnd::Heading(_))) {
                        break;
                    }
                    append(&mut title, part);
                }
                depth = 0;
                block = block
                    .text_size(px(size))
                    .line_height(px(height))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(rgb(0xe6e6e8))
                    .child(title);
            }
            Event::Start(Tag::Table(align)) => {
                let mut rows = Vec::new();
                for (part, _) in events.by_ref() {
                    match part {
                        Event::End(TagEnd::Table) => break,
                        Event::Start(Tag::TableHead | Tag::TableRow) => {
                            rows.push(Vec::<String>::new())
                        }
                        Event::Start(Tag::TableCell) => {
                            if let Some(row) = rows.last_mut() {
                                row.push(String::new());
                            }
                        }
                        event => {
                            if let Some(cell) = rows.last_mut().and_then(|row| row.last_mut()) {
                                append(cell, event)
                            }
                        }
                    }
                }
                depth = 0;
                block = block.overflow_x_scroll().child(table(rows, &align));
            }
            _ => {
                // Nested paragraphs share one TextView, so reserve the same
                // breathing room as between adjacent top-level paragraphs.
                if matches!(event, Event::Start(Tag::List(_) | Tag::BlockQuote(_))) {
                    block = block.py(px(5.));
                }
                let raw: SharedString = source[span].to_owned().into();
                let text = model::markdown(&raw);
                block = block.child(
                    TextView::markdown(
                        SharedString::from(format!("body-{index}-{start}")),
                        text,
                        window,
                        cx,
                    )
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

fn append(out: &mut String, event: Event<'_>) {
    match event {
        Event::Text(s) | Event::Code(s) | Event::InlineHtml(s) => out.push_str(&s),
        Event::HardBreak | Event::SoftBreak => out.push(' '),
        _ => {}
    }
}

fn table(rows: Vec<Vec<String>>, align: &[Alignment]) -> Div {
    let mut weights = vec![10usize; align.len()];
    for row in &rows {
        for (cell, width) in row.iter().zip(&mut weights) {
            *width = (*width).max(cell.chars().take(36).count());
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
                    .child(text),
            );
        }
        grid = grid.child(line);
    }
    grid
}
