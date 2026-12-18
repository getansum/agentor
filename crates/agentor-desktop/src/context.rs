use crate::theme::*;
use agentor_desktop_model::context::Props;
use gpui::{Div, div, prelude::*, rgb};

pub fn render(props: &Props) -> Div {
    let panel = div().flex().flex_col().text_color(rgb(MUTED));
    match props {
        Props::Pending => panel.child("No context report yet"),
        Props::Unavailable => panel.child("Context report unavailable"),
        Props::Ready(report) => panel
            .child(
                row(SESSION)
                    .text_color(rgb(ACCENT))
                    .child("Tokens and history"),
            )
            .children(report.rows().into_iter().map(|(label, value)| {
                row(CONTROL)
                    .child(div().flex_1().child(label))
                    .child(div().text_color(rgb(TEXT)).child(value))
            })),
    }
}
