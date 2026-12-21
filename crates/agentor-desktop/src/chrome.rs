//! Shared controls for the workspace shell. Window actions stay in GPUI TitleBar.
use crate::theme::*;
use crate::ui::{control, icon};
use gpui::{prelude::*, *};
use gpui_component::{IconName, TitleBar};

pub fn title(
    projects: bool,
    activity: bool,
    toggle_projects: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    toggle_activity: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> impl IntoElement {
    TitleBar::new().child(
        row(HEADER)
            .flex_1()
            .px(px(8.))
            .child(div().text_color(rgb(ACCENT)).child(icon(IconName::Bot)))
            .child("Agentor")
            .child(div().flex_1())
            .child(
                div().debug_selector(|| "toggle-projects".into()).child(
                    control(
                        if projects {
                            "Hide projects"
                        } else {
                            "Show projects"
                        },
                        IconName::PanelLeft,
                        projects,
                    )
                    .on_click(toggle_projects),
                ),
            )
            .child(
                div().debug_selector(|| "toggle-activity".into()).child(
                    control(
                        if activity {
                            "Hide activity"
                        } else {
                            "Show activity"
                        },
                        IconName::PanelRight,
                        activity,
                    )
                    .on_click(toggle_activity),
                ),
            ),
    )
}
