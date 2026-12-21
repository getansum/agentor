//! One goal occupies one row in the virtualized activity list.
use crate::{theme::*, ui::icon};
use agentor_desktop_model::activity::{CriterionStatus, Goal, GoalStatus};
use gpui::{prelude::*, *};
use gpui_component::{IconName, tooltip::Tooltip};

const SUCCESS: u32 = 0x89c9a5;
const FAILURE: u32 = 0xf2a3a3;

pub(super) fn render(goal: &Goal) -> Div {
    let (label, color, marker) = match goal.status {
        GoalStatus::Active => (
            "Active goal",
            ACCENT,
            crate::spinner::running(ACCENT).into_any_element(),
        ),
        GoalStatus::Completed => (
            "Completed goal",
            SUCCESS,
            icon(IconName::CircleCheck).into_any_element(),
        ),
        GoalStatus::Cancelled => (
            "Cancelled goal",
            DIM,
            icon(IconName::CircleX).into_any_element(),
        ),
    };
    let total = goal.criteria.len();
    let verified = goal
        .criteria
        .iter()
        .filter(|(_, status)| *status == CriterionStatus::Verified)
        .count();
    let header = row(21.)
        .child(
            row(21.)
                .id("goal-status")
                .text_color(rgb(color))
                .tooltip(move |w, cx| Tooltip::new(label).build(w, cx))
                .child(marker)
                .child(heading().child("Goal")),
        )
        .when(total > 0, |s| {
            s.child(div().flex_1()).child(
                div()
                    .id("goal-count")
                    .px_1()
                    .rounded_md()
                    .bg(raised_bg())
                    .text_color(rgb(color))
                    .tooltip(|w, cx| Tooltip::new("Verified criteria").build(w, cx))
                    .child(format!("{verified}/{total}")),
            )
        });
    div()
        .p_2()
        .flex()
        .flex_col()
        .gap_1()
        .border_b_1()
        .border_color(edge_color())
        .text_size(px(12.))
        .line_height(px(17.))
        .child(header)
        .child(
            div()
                .text_size(px(13.))
                .line_height(px(18.))
                .font_weight(FontWeight::MEDIUM)
                .text_color(rgb(TEXT))
                .child(goal.outcome.clone()),
        )
        .when(total > 0, |s| {
            s.child(
                div()
                    .debug_selector(|| "goal-progress".into())
                    .h(px(2.))
                    .rounded_full()
                    .bg(raised_bg())
                    .child(
                        div()
                            .debug_selector(|| "goal-fill".into())
                            .h_full()
                            .w(relative(verified as f32 / total as f32))
                            .rounded_full()
                            .bg(rgb(color)),
                    ),
            )
        })
        .children(
            goal.criteria
                .iter()
                .enumerate()
                .map(|(index, (text, status))| criterion(index, text, *status, goal.status)),
        )
}

fn criterion(index: usize, text: &str, status: CriterionStatus, goal: GoalStatus) -> Div {
    let (label, marker, color) = match status {
        CriterionStatus::Pending => ("Pending", IconName::Ellipsis, DIM),
        CriterionStatus::InProgress if goal == GoalStatus::Active => {
            ("In progress", IconName::ArrowRight, ACCENT)
        }
        CriterionStatus::InProgress => ("Unfinished", IconName::Minus, DIM),
        CriterionStatus::Verified => ("Verified", IconName::CircleCheck, SUCCESS),
        CriterionStatus::Failed => ("Failed", IconName::CircleX, FAILURE),
        CriterionStatus::Blocked => ("Blocked", IconName::TriangleAlert, AMBER),
    };
    div()
        .flex()
        .gap(px(6.))
        .child(
            row(17.)
                .id(("goal-criterion", index))
                .text_color(rgb(color))
                .tooltip(move |w, cx| Tooltip::new(label).build(w, cx))
                .child(icon(marker)),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .text_color(rgb(match status {
                    CriterionStatus::Pending | CriterionStatus::Verified => MUTED,
                    _ => color,
                }))
                .child(text.to_owned()),
        )
}
