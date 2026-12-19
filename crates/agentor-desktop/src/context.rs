use crate::theme::*;
use agentor_desktop_model::context::{Kind, Props, tokens};
use gpui::{Div, div, prelude::*, px, rgb};

fn color(k: Kind) -> u32 {
    match k {
        Kind::Instructions => 0xb89bfa,
        Kind::Project => 0x68ccb6,
        Kind::Tools => 0xf0b36c,
        Kind::Messages | Kind::Used => ACCENT,
        Kind::Results => 0xe689a7,
        Kind::Other => 0x9fa9c9,
        Kind::Reserve => 0x687280,
        Kind::Free => 0x383c42,
    }
}

pub fn render(props: &Props) -> Div {
    let panel = div()
        .flex()
        .flex_col()
        .text_size(px(12.))
        .text_color(rgb(MUTED));
    let usage = match props {
        Props::Pending { window } => {
            return panel.child(window.map_or_else(
                || "Waiting for first request".to_string(),
                |n| format!("{} tokens · Waiting for first request", tokens(n)),
            ));
        }
        Props::Ready(report) => report.usage(),
    };
    let Some(u) = usage else {
        return panel.child("Usage unavailable");
    };
    panel
        .child(
            row(SESSION)
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .text_color(rgb(TEXT))
                        .child(u.headline),
                )
                .child(div().text_color(rgb(ACCENT)).child(u.percent)),
        )
        .child(div().flex().flex_wrap().w_full().gap(px(2.)).children(
            u.cells.into_iter().enumerate().map(|(index, kind)| {
                div()
                    .debug_selector(|| format!("context-cell-{index}"))
                    .size(px(9.))
                    .flex_shrink_0()
                    .rounded(px(2.))
                    .bg(rgb(color(kind)))
            }),
        ))
        .children(
            u.warning
                .map(|warning| div().text_color(rgb(AMBER)).child(warning)),
        )
        .child(div().mt_1().child("Estimated breakdown"))
        .children(u.segments.into_iter().map(|(kind, count)| {
            row(CONTROL)
                .child(div().size(px(9.)).rounded(px(2.)).bg(rgb(color(kind))))
                .child(div().flex_1().min_w_0().truncate().child(kind.label()))
                .child(div().text_color(rgb(TEXT)).child(tokens(count)))
        }))
}

#[gpui::test]
fn context_cells_keep_their_size_and_wrap_with_panel_width(cx: &mut gpui::TestAppContext) {
    use gpui::{Context, IntoElement, Render, Window, size};

    struct ContextPanel;
    impl Render for ContextPanel {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            div()
                .size_full()
                .child(render(&agentor_desktop_model::context::example()))
        }
    }

    let (_, window) = cx.add_window_view(|_, _| ContextPanel);
    for (width, columns) in [(110., 10), (220., 20)] {
        window.simulate_resize(size(px(width), px(600.)));
        window.run_until_parked();
        let first = window.debug_bounds("context-cell-0").unwrap();
        let (last, next) = if columns == 10 {
            ("context-cell-9", "context-cell-10")
        } else {
            ("context-cell-19", "context-cell-20")
        };
        let last = window.debug_bounds(last).unwrap();
        let next = window.debug_bounds(next).unwrap();
        for cell in [first, last, next] {
            assert_eq!(cell.size, size(px(9.), px(9.)));
        }
        assert_eq!(last.top(), first.top());
        assert_eq!(next.left(), first.left());
        assert_eq!(next.top() - first.top(), px(11.));
    }
}
