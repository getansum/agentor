use super::*;
use crate::theme::PANEL;
use agentor_desktop_model::tool_detail::terminal::Terminal;
pub(super) fn render(_key: usize, data: Terminal) -> Div {
    div()
        .rounded(px(6.))
        .bg(rgb(PANEL))
        .p_2()
        .font_family("Lilex")
        .text_size(px(12.))
        .line_height(px(18.))
        .when_some(data.command, |panel, cmd| {
            panel.child(
                div()
                    .flex()
                    .items_start()
                    .gap_2()
                    .pb_1()
                    .child(div().text_color(rgb(ACCENT)).child("$"))
                    .child(div().min_w_0().flex_1().child(cmd.clone()))
                    .child(copy_button("Copy command", cmd.into())),
            )
        })
        .when(!data.stdout.is_empty(), |s| {
            s.child(div().child(data.stdout))
        })
        .when(!data.stderr.is_empty(), |s| {
            s.child(
                div()
                    .text_color(rgb(if data.failed { AMBER } else { TEXT }))
                    .child(data.stderr),
            )
        })
        .when(!data.status.is_empty(), |s| {
            s.child(
                div()
                    .text_color(rgb(if data.failed { AMBER } else { MUTED }))
                    .child(data.status),
            )
        })
}
