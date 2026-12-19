use crate::theme::*;
use agentor_desktop_model::tasks::Props;
use agentor_protocol::TaskState;
use gpui::{Div, div, prelude::*, px, rgb};

pub fn render_heading() -> Div {
    div()
        .border_t_1()
        .border_color(rgb(EDGE))
        .px_2()
        .pt_2()
        .child(heading().child("Tasks"))
}

pub fn render_row(tasks: &Props, index: usize) -> Div {
    let Some(task) = tasks.tasks.get(index) else {
        return div()
            .px_2()
            .pb_2()
            .text_color(rgb(MUTED))
            .child("No background tasks");
    };
    let (color, marker) = match task.status {
        TaskState::Queued => (MUTED, Some("○")),
        TaskState::Running => (ACCENT, None),
        TaskState::Cancelling => (AMBER, None),
        TaskState::Completed => (TEXT, Some("✓")),
        TaskState::Failed => (AMBER, Some("×")),
        TaskState::Cancelled => (DIM, Some("–")),
        TaskState::Interrupted => (AMBER, Some("!")),
    };
    let indicator = div()
        .id(("task-status", index))
        .flex()
        .items_center()
        .flex_shrink_0()
        .w(px(14.))
        .text_color(rgb(color))
        .when_some(marker, |d, marker| d.child(marker))
        .when(marker.is_none(), |d| {
            d.child(crate::spinner::running(color))
        });
    row(SESSION).px_2().child(indicator).child(
        div()
            .flex_1()
            .min_w_0()
            .truncate()
            .child(tasks.title(task.id)),
    )
}
