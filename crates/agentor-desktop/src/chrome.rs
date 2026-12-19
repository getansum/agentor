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
            .child(control("Toggle activity", IconName::PanelRight, activity).on_click(toggle)),
    )
}
