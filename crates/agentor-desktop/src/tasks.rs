use crate::theme::*;
use agentor_desktop_model::tasks::title;
use agentor_protocol::{TaskProjection, TaskState};
use gpui::{Div, div, prelude::*, rgb};

pub fn render_heading() -> Div {
    div()
        .border_t_1()
        .border_color(rgb(EDGE))
        .px_2()
        .pt_2()
        .child(heading().child("Tasks"))
}

pub fn render_row(task: Option<&TaskProjection>, index: usize) -> Div {
    let Some(task) = task else {
        return div()
            .px_2()
            .pb_2()
            .text_color(rgb(MUTED))
            .child("No background tasks");
    };
    let (label, color) = match task.status {
        TaskState::Queued => ("Queued", MUTED),
        TaskState::Running => ("Running", ACCENT),
        TaskState::Cancelling => ("Cancelling", AMBER),
        TaskState::Completed => ("Completed", TEXT),
        TaskState::Failed => ("Failed", AMBER),
        TaskState::Cancelled => ("Cancelled", DIM),
        TaskState::Interrupted => ("Interrupted", AMBER),
    };
    row(SESSION)
        .px_2()
        .text_color(rgb(MUTED))
        .child(div().flex_1().min_w_0().truncate().child(title(task.id)))
        .when(
            matches!(task.status, TaskState::Running | TaskState::Cancelling),
            |s| {
                s.child(
                    div()
                        .id(("task", index))
                        .child(crate::spinner::running(color)),
                )
            },
        )
        .child(div().text_color(rgb(color)).child(label))
}
