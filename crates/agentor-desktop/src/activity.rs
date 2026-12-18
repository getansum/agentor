use crate::theme::{ACCENT, DIM, heading};
use agentor_desktop_model::activity::Activity;
use gpui::{prelude::*, *};

pub fn render(data: &Activity) -> Div {
    let mut body = div().p_3().child(heading().child("Tool calls"));
    if let Some(tool) = &data.active {
        body = body.child(
            div()
                .py_2()
                .text_color(rgb(ACCENT))
                .child(format!("Running · {}", tool.name)),
        );
    }
    if data.recent.is_empty() && data.active.is_none() {
        body = body.child(
            div()
                .py_2()
                .text_color(rgb(DIM))
                .child("No tool calls observed"),
        );
    }
    body.children(
        data.recent
            .iter()
            .map(|line| div().py_1().child(line.clone())),
    )
}
