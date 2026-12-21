use super::*;
use agentor_desktop_model::tool_detail::sources::{Row::*, Sources};
pub(super) fn render(_key: usize, data: Sources) -> Div {
    let mut path = String::new();
    div().children(data.0.into_iter().map(|row| {
        match row {
            File(p) => {
                path = p.clone();
                div().text_color(rgb(MUTED)).py_1().child(p)
            }
            Note(s) => div().text_color(rgb(MUTED)).child(s),
            Warning(s) => div().text_color(rgb(AMBER)).child(s),
            Entry(text, meta) => div()
                .flex()
                .gap_2()
                .py_1()
                .child(div().min_w_0().flex_1().child(text))
                .child(div().text_color(rgb(MUTED)).text_size(px(12.)).child(meta)),
            Line(n, text, hit) => div()
                .flex()
                .gap_2()
                .font_family("Lilex")
                .text_size(px(12.))
                .when(hit, |s| s.bg(rgb(SELECTED)))
                .child(
                    div()
                        .w(px(48.))
                        .flex_shrink_0()
                        .text_right()
                        .text_color(rgb(if hit { ACCENT } else { MUTED }))
                        .child(n.to_string()),
                )
                .child(
                    div()
                        .min_w_0()
                        .flex_1()
                        .child(super::syntax::line(text, &path)),
                ),
        }
    }))
}
