use super::*;
use agentor_desktop_model::{
    conversation::Tool,
    tool_detail::{Block, Detail, Style, project},
};

impl Conversation {
    pub(super) fn tool_detail(&self, tool: &Tool, running: bool) -> impl IntoElement {
        let key = tool.key().0 as usize;
        let live = self
            .live_tools
            .get(&tool.call_id)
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
            .child(DetailScroll {
                key,
                content,
                chat: self.scroll.clone(),
            })
    }
}

#[derive(IntoElement)]
struct DetailScroll {
    key: usize,
    content: Div,
    chat: ListState,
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
        let chat = self.chat;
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
                    .when(overflow, |s| {
                        s.occlude().on_scroll_wheel(move |_, _, cx| {
                            chain_wheel_to_chat(&scroll, &chat, view, cx)
                        })
                    })
                    .pr_1()
                    .pb_1()
                    .child(self.content),
            )
    }
}

/// Wheel listeners run in reverse paint order, so the div's built-in scroll
/// listener has already applied the delta to the detail by the time this runs.
/// Whatever landed outside the clampable range is the leftover for the chat
/// list: the detail scrolls first and the chat takes the remainder once the
/// detail sits at its top or bottom edge, like native scroll chaining.
fn chain_wheel_to_chat(detail: &ScrollHandle, chat: &ListState, view: EntityId, cx: &mut App) {
    let offset = detail.offset();
    let max = detail.max_offset().height;
    let clamped = offset.y.clamp(-max, px(0.));
    let leftover = offset.y - clamped;
    if leftover == px(0.) {
        return;
    }
    detail.set_offset(point(offset.x, clamped));
    let scroll_max = chat.max_offset_for_scrollbar().height;
    let raw = -chat.scroll_px_offset_for_scrollbar().y;
    // The pinned-to-bottom fallback reports the whole content as the offset;
    // treat it and any transient overshoot as the true bottom.
    let current = raw.min(scroll_max);
    if (leftover > px(0.) && current <= px(0.)) || (leftover < px(0.) && current >= scroll_max) {
        return;
    }
    let target = (current - leftover).clamp(px(0.), scroll_max);
    if target == current {
        return;
    }
    if raw > scroll_max {
        // Land on the real bottom edge first so scroll_by measures from it
        // instead of from the pinned fallback offset.
        chat.scroll_by(scroll_max - raw);
    }
    if target >= scroll_max {
        // The chat's own idiom for its bottom edge; the layout pins it there.
        chat.scroll_to(ListOffset {
            item_ix: chat.item_count(),
            offset_in_item: px(0.),
        });
    } else {
        chat.scroll_by(target - current);
    }
    cx.notify(view);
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
        Context, ListAlignment, ListState, Pixels, ScrollDelta, ScrollWheelEvent, TestAppContext,
        VisualTestContext, Window, div, list, point, prelude::*, px, size,
    };

    /// One row holds the 960px detail under its 320px viewport (644px of
    /// scrollable overflow including the 4px bottom padding); other rows pad
    /// the chat content.
    struct Fixture(ListState, usize);
    impl Render for Fixture {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            let chat = self.0.clone();
            let long = self.1;
            list(self.0.clone(), move |i, _, _| {
                div()
                    .debug_selector(move || format!("outer-{i}"))
                    .child(DetailScroll {
                        key: i,
                        chat: chat.clone(),
                        content: div().h(px(if i == long { 960. } else { 90. })).child(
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

    fn wheel(cx: &mut VisualTestContext, down: bool) {
        let dy = if down { -60. } else { 60. };
        cx.simulate_event(ScrollWheelEvent {
            position: point(px(50.), px(10.)),
            delta: ScrollDelta::Pixels(point(px(0.), px(dy))),
            ..Default::default()
        });
        cx.run_until_parked();
    }

    fn bounds(cx: &mut VisualTestContext, selector: &'static str) -> Pixels {
        cx.debug_bounds(selector).unwrap().top()
    }

    #[gpui::test]
    fn wheel_chains_from_details_to_chat(cx: &mut TestAppContext) {
        let (_, cx) =
            cx.add_window_view(|_, _| Fixture(ListState::new(8, ListAlignment::Top, px(500.)), 0));
        cx.simulate_resize(size(px(600.), px(480.)));
        cx.run_until_parked();
        let top = bounds(cx, "outer-0");
        let content_top = bounds(cx, "inner-0");

        // The detail consumes the wheel first.
        for _ in 0..10 {
            wheel(cx, true);
        }
        assert_eq!(bounds(cx, "inner-0"), content_top - px(600.));
        assert_eq!(bounds(cx, "outer-0"), top);

        // Past the detail's bottom edge the leftover scrolls the chat while
        // the wheel stays over the detail.
        for _ in 0..5 {
            wheel(cx, true);
        }
        assert_eq!(bounds(cx, "outer-0"), top - px(256.));
        assert_eq!(bounds(cx, "inner-0"), bounds(cx, "outer-0") - px(644.));

        // Wheeling up unwinds the detail first, then scrolls the chat back.
        for _ in 0..15 {
            wheel(cx, false);
        }
        assert_eq!(bounds(cx, "inner-0"), bounds(cx, "outer-0"));
        assert_eq!(bounds(cx, "outer-0"), top);
        wheel(cx, false);
        assert_eq!(bounds(cx, "outer-0"), top);
    }

    #[gpui::test]
    fn wheel_at_detail_edges_keeps_pinned_chat_stable(cx: &mut TestAppContext) {
        // Detail row plus one 90px message under a 400px viewport: the chat has
        // a little overflow and starts pinned to its bottom edge.
        let state = ListState::new(2, ListAlignment::Bottom, px(100.));
        let tracker = state.clone();
        let (_, cx) = cx.add_window_view(|_, _| Fixture(state, 0));
        cx.simulate_resize(size(px(600.), px(400.)));
        cx.run_until_parked();

        // Wheeling down at the detail's bottom edge keeps the chat pinned.
        for _ in 0..11 {
            wheel(cx, true);
        }
        let at = tracker.logical_scroll_top();
        assert_eq!((at.item_ix, at.offset_in_item), (2, px(0.)));
        assert_eq!(bounds(cx, "inner-0"), bounds(cx, "outer-0") - px(644.));

        // Wheeling up first unwinds the detail, then unpins the chat.
        for _ in 0..11 {
            wheel(cx, false);
        }
        let at = tracker.logical_scroll_top();
        assert_eq!((at.item_ix, at.offset_in_item), (0, px(0.)));
        assert_eq!(bounds(cx, "outer-0"), px(0.));
    }

    #[gpui::test]
    fn wheel_over_short_details_scrolls_chat(cx: &mut TestAppContext) {
        let (_, cx) =
            cx.add_window_view(|_, _| Fixture(ListState::new(8, ListAlignment::Top, px(500.)), 1));
        cx.simulate_resize(size(px(600.), px(480.)));
        cx.run_until_parked();
        let start = bounds(cx, "outer-0");
        cx.simulate_event(ScrollWheelEvent {
            position: point(px(50.), px(40.)),
            delta: ScrollDelta::Pixels(point(px(0.), px(-60.))),
            ..Default::default()
        });
        cx.run_until_parked();
        // The short detail has nothing to scroll, so the chat moves right away.
        assert!(bounds(cx, "outer-0") < start);
    }
}
