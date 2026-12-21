use super::*;
use agentor_desktop_model::{
    activity::ToolDetail,
    tool_detail::{Block, Detail, Style, project},
};

impl Conversation {
    pub(super) fn tool_detail(&self, tool: &ToolDetail, running: bool) -> impl IntoElement {
        let key = tool.key;
        let live = self
            .live_tools
            .get(&tool.id)
            .filter(|_| running)
            .map(|[out, err]| [out.as_str(), err.as_str()]);
        let content = match project(tool, live, running) {
            Detail::Terminal(data) => terminal::render(key, data),
            Detail::Changes(data) => changes::render(key, data),
            Detail::Sources(data) => sources::render(key, data),
            Detail::Sections(rows) => div()
                .flex()
                .flex_col()
                .gap(px(2.))
                .children(rows.into_iter().map(section)),
        };
        div()
            .ml(px(30.))
            .mr_2()
            .mb_1()
            .overflow_hidden()
            .text_color(rgb(TEXT))
            .text_size(px(13.))
            .line_height(px(18.))
            .child(DetailScroll { key, content })
    }
}

#[derive(IntoElement)]
struct DetailScroll {
    key: usize,
    content: Div,
}

impl RenderOnce for DetailScroll {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let key = self.key;
        let handle = window.use_keyed_state(("detail-scroll", key), cx, |_, _| ScrollHandle::new());
        let scroll = handle.read(cx).clone();
        let overflow = scroll.max_offset().height > px(0.);
        // GPUI List registers its wheel handler after painting its children.
        // Block its hitbox only when this detail actually has scrollable content.
        let view = window.current_view();
        div()
            .on_children_prepainted(move |_, _, cx| {
                if overflow != (handle.read(cx).max_offset().height > px(0.)) {
                    cx.notify(view);
                }
            })
            .child(
                div()
                    .id(("tool-details", key))
                    .debug_selector(|| format!("tool-details-{key}"))
                    .max_h(px(320.))
                    .overflow_y_scroll()
                    .track_scroll(&scroll)
                    .when(overflow, |s| s.occlude())
                    .pr_1()
                    .pb_1()
                    .child(self.content),
            )
    }
}

fn section(Block { label, body, style }: Block) -> Div {
    use Style::*;
    let color = match style {
        Warning | Removed => AMBER,
        Success | Added => 0x89c9a5,
        Link => ACCENT,
        Heading | Item => TEXT,
        _ => MUTED,
    };
    let code = matches!(style, Code | Added | Removed);
    div()
        .min_w_0()
        .py(px(2.))
        .when(
            style == Link && (body.starts_with("https://") || body.starts_with("http://")),
            |s| {
                let url = body.clone();
                s.cursor_pointer()
                    .on_mouse_up(MouseButton::Left, move |_, _, cx| cx.open_url(&url))
            },
        )
        .when(style == Quote, |s| s.text_color(rgb(MUTED)))
        .when(!label.is_empty(), |s| {
            s.child(
                div()
                    .text_color(rgb(color))
                    .font_weight(FontWeight::SEMIBOLD)
                    .when(!matches!(style, Item | Heading | Link), |s| {
                        s.text_size(px(12.))
                    })
                    .child(label),
            )
        })
        .when(!body.is_empty(), |s| {
            s.child(
                div()
                    .min_w_0()
                    .when(code, |s| {
                        s.px_2()
                            .py_1()
                            .bg(rgba(0x00000025))
                            .rounded(px(5.))
                            .font_family("Lilex")
                            .text_size(px(12.))
                    })
                    .when(style == Heading, |s| s.font_weight(FontWeight::SEMIBOLD))
                    .when(matches!(style, Empty | Item | Link), |s| {
                        s.text_color(rgb(MUTED))
                    })
                    .when(matches!(style, Warning | Success | Added | Removed), |s| {
                        s.text_color(rgb(color))
                    })
                    .child(body),
            )
        })
}

#[cfg(test)]
mod scroll_tests {
    use super::DetailScroll;
    use gpui::{
        Context, ListAlignment, ListState, ScrollDelta, ScrollWheelEvent, TestAppContext,
        VisualTestContext, Window, div, list, point, prelude::*, px, size,
    };
    #[gpui::test]
    fn wheel_stays_inside_long_details(cx: &mut TestAppContext) {
        struct Fixture(ListState);
        impl Render for Fixture {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                list(self.0.clone(), |i, _, _| {
                    div()
                        .debug_selector(move || format!("outer-{i}"))
                        .child(DetailScroll {
                            key: i,
                            content: div().h(px(if i == 0 { 960. } else { 90. })).child(
                                div()
                                    .h(px(20.))
                                    .debug_selector(move || format!("inner-{i}")),
                            ),
                        })
                        .into_any_element()
                })
                .size_full()
            }
        }
        let (_, cx) =
            cx.add_window_view(|_, _| Fixture(ListState::new(8, ListAlignment::Top, px(500.))));
        cx.simulate_resize(size(px(600.), px(480.)));
        cx.run_until_parked();
        let wheel = |cx: &mut VisualTestContext, y: f32| {
            cx.simulate_event(ScrollWheelEvent {
                position: point(px(50.), px(y)),
                delta: ScrollDelta::Pixels(point(px(0.), px(-60.))),
                ..Default::default()
            });
            cx.run_until_parked();
        };
        let start = cx.debug_bounds("outer-0").unwrap().top();
        let inner = cx.debug_bounds("inner-0").unwrap().top();
        wheel(cx, 100.);
        assert!(cx.debug_bounds("inner-0").unwrap().top() < inner);
        for _ in 0..15 {
            wheel(cx, 100.);
        }
        assert_eq!(cx.debug_bounds("outer-0").unwrap().top(), start);
        wheel(cx, 360.);
        assert!(cx.debug_bounds("outer-0").unwrap().top() < start);
    }
}
