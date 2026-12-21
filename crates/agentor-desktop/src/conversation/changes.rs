use super::*;
use agentor_desktop_model::tool_detail::changes::{Changes, Row::*};
pub(super) fn render(_key: usize, data: Changes) -> Div {
    let mut path = String::new();
    div().children(data.rows.into_iter().map(|row| match row {
        File(p) => {
            path = p.clone();
            div().py_1().text_color(rgb(MUTED)).child(p)
        }
        Note(s) => div().text_color(rgb(MUTED)).child(s),
        Warning(s) => div().text_color(rgb(AMBER)).child(s),
        Line {
            old,
            new,
            sign,
            text,
        } => {
            let (bg, fg) = match sign {
                '+' => (0x44d4981c, 0x89c9a5),
                '-' => (0xf36e821f, 0xf2a3a3),
                _ => (0, MUTED),
            };
            div()
                .flex()
                .items_start()
                .bg(rgba(bg))
                .font_family("Lilex")
                .text_size(px(12.))
                .children([old, new].into_iter().map(|n| {
                    div()
                        .min_w(px(31.))
                        .flex_shrink_0()
                        .text_right()
                        .text_color(rgb(crate::theme::DIM))
                        .child(n.map(|n| n.to_string()).unwrap_or_default())
                }))
                .child(div().mx_2().text_color(rgb(fg)).child(sign.to_string()))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .child(super::syntax::line(text, &path)),
                )
        }
    }))
}
