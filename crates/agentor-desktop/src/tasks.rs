use crate::{theme::*, ui::control};
use agentor_desktop_model::tasks::Props;
use agentor_protocol::{TaskIdentity, TaskState};
use gpui::{App, ClickEvent, Div, Window, div, prelude::*, px, rgb};
use gpui_component::IconName;

pub fn render_heading() -> Div {
    div()
        .border_t_1()
        .border_color(rgb(EDGE))
        .px_2()
        .pt_2()
        .child(heading().child("Tasks"))
}

pub fn render_row<F>(
    tasks: &Props,
    index: usize,
    pending: bool,
    cancel: impl FnOnce(TaskIdentity) -> F,
) -> Div
where
    F: Fn(&ClickEvent, &mut Window, &mut App) + 'static,
{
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
    // A virtual list measures each row independently; fill its available width
    // so the title truncates instead of pushing the cancel button offscreen.
    let body = row(SESSION).w_full().px_2().child(indicator).child(
        div()
            .flex_1()
            .min_w_0()
            .truncate()
            .text_color(rgb(if task.status.is_terminal() {
                MUTED
            } else {
                TEXT
            }))
            .when(
                task.id.task_type == agentor_protocol::TaskType::Process,
                |s| s.font_family("Lilex").text_size(px(12.)),
            )
            .child(tasks.title(task.id)),
    );
    if !pending && matches!(task.status, TaskState::Queued | TaskState::Running) {
        body.child(
            div()
                .id(("cancel-task", index))
                .debug_selector(|| format!("cancel-task-{index}"))
                .flex_shrink_0()
                .child(control("Cancel task", IconName::Close, false).on_click(cancel(task.id))),
        )
    } else {
        body
    }
}
