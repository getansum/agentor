use crate::{theme::*, ui::icon};
use agentor_desktop_model::notifications::{Banner, Outcome};
use gpui::{prelude::*, *};
use gpui_component::{
    IconName, Sizable,
    button::{Button, ButtonVariants},
};

pub fn card(
    banner: Banner,
    title: Option<&str>,
    open: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    dismiss: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> impl IntoElement {
    let (label, glyph, tint, badge) = match banner.outcome {
        Outcome::Finished => ("Response ready", IconName::CircleCheck, 0x89c9a5, 0x23352d),
        Outcome::Failed => ("Response failed", IconName::CircleX, 0xf2a3a3, 0x3a282b),
        Outcome::WorkerPermission => (
            "Agent needs approval",
            IconName::TriangleAlert,
            AMBER,
            0x392f24,
        ),
        Outcome::WorkerQuestion => ("Agent needs an answer", IconName::Info, AMBER, 0x392f24),
        Outcome::Question => ("Answer needed", IconName::Info, AMBER, 0x392f24),
    };
    let title = title
        .filter(|title| !title.trim().is_empty())
        .map_or_else(|| format!("Session #{}", banner.number), str::to_owned);
    div()
        .debug_selector(|| "background-notification".into())
        .w_full()
        .max_w(px(420.))
        .flex()
        .items_center()
        .gap_3()
        .px_3()
        .py_2()
        .rounded_lg()
        .border_1()
        .border_color(rgb(RAISED))
        .bg(rgb(CANVAS))
        .child(
            div()
                .size(px(32.))
                .flex_shrink_0()
                .flex()
                .items_center()
                .justify_center()
                .rounded_md()
                .text_color(rgb(tint))
                .bg(rgb(badge))
                .child(icon(glyph)),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .flex()
                .flex_col()
                .child(
                    div()
                        .text_size(px(13.))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(rgb(TEXT))
                        .child(label),
                )
                .child(
                    div()
                        .truncate()
                        .text_size(px(12.))
                        .text_color(rgb(DIM))
                        .child(title),
                ),
        )
        .when(banner.remaining > 0, |el| {
            el.child(
                div()
                    .flex_shrink_0()
                    .rounded_md()
                    .px_1()
                    .bg(rgb(RAISED))
                    .text_color(rgb(MUTED))
                    .child(format!("+{}", banner.remaining)),
            )
        })
        .child(
            div()
                .debug_selector(|| "open-background-notification".into())
                .flex_shrink_0()
                .child(
                    Button::new(("open-notification", banner.number as usize))
                        .small()
                        .ghost()
                        .label("Open")
                        .icon(IconName::ChevronRight)
                        .on_click(open),
                ),
        )
        .child(
            div()
                .debug_selector(|| "dismiss-background-notification".into())
                .flex_shrink_0()
                .child(
                    crate::ui::control("Dismiss notification", IconName::Close, false)
                        .on_click(dismiss),
                ),
        )
}
