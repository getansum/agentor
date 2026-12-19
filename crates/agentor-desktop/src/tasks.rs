use crate::theme::*;
use agentor_desktop_model::tasks::{Props, title};
use agentor_protocol::TaskState;
use gpui::{Div, div, prelude::*, rgb};

pub fn render(props: &Props) -> Div {
    let list = div().flex().flex_col().text_color(rgb(MUTED));
    if props.tasks.is_empty() {
        return list.child("No background tasks");
    }
    list.children(props.tasks.iter().enumerate().map(|(index, task)| {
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
    }))
}
