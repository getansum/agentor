//! Shared controls for the workspace shell. Window actions stay in GPUI TitleBar.
use crate::theme::*;
use crate::ui::{control, icon};
use gpui::{prelude::*, *};
use gpui_component::{IconName, TitleBar};

pub fn title(
    activity: bool,
    toggle: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> impl IntoElement {
    TitleBar::new().child(
        row(HEADER)
            .flex_1()
            .px(px(8.))
            .child(div().text_color(rgb(ACCENT)).child(icon(IconName::Bot)))
            .child("Agentor")
            .child(div().flex_1())
            .child(
                row(CONTROL)
                    .w(px(330.))
                    .rounded(px(4.))
                    .border_1()
                    .border_color(rgb(EDGE))
                    .px(px(8.))
                    .bg(rgb(CANVAS))
                    .text_color(rgb(DIM))
                    .child(icon(IconName::Search))
                    .child("Commands"),
            )
            .child(div().flex_1())
            .child(control("Toggle activity", IconName::PanelRight, activity).on_click(toggle)),
    )
}

pub fn status(project: &str, status: &'static str) -> impl IntoElement {
    row(STATUS)
        .border_t_1()
        .border_color(rgb(EDGE))
        .px(px(10.))
        .text_color(rgb(MUTED))
        .child(icon(IconName::Folder))
        .child(div().truncate().child(project.to_owned()))
        .child(div().flex_1())
        .child(
            div()
                .text_color(rgb(if status == "Ready" { MUTED } else { AMBER }))
                .child(status),
        )
}
