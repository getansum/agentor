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
        .children(u.cells.chunks(20).map(|cells| {
            div().flex().w_full().gap(px(2.)).mb(px(2.)).children(
                cells
                    .iter()
                    .map(|k| div().flex_1().h(px(9.)).rounded(px(2.)).bg(rgb(color(*k)))),
            )
        }))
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
