use crate::theme::{AMBER, EDGE, TEXT, row};
use agentor_desktop_model::notifications::{Banner, Outcome};
use gpui::{prelude::*, *};
use gpui_component::button::Button;

pub fn bar(
    banner: Banner,
    open: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> impl IntoElement {
    let (label, color) = match banner.outcome {
        Outcome::Finished => ("Turn finished", TEXT),
        Outcome::Failed => ("Turn failed", AMBER),
        Outcome::Question => ("Answer needed", AMBER),
    };
    row(38.)
        .px_3()
        .border_t_1()
        .border_color(rgb(EDGE))
        .text_color(rgb(color))
        .child(format!("Session #{} · {label}", banner.number))
        .when(banner.remaining > 0, |s| {
            s.child(format!("+{} more", banner.remaining))
        })
        .child(div().flex_1())
        .child(
            Button::new(("open-notification", banner.number as usize))
                .label("Open")
                .on_click(open),
        )
}
