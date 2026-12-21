//! Elements placed outside the navigator by the host.
use super::{Event, Sessions};
use crate::theme::*;
use gpui::{prelude::*, *};
use gpui_component::input::Input;

impl Sessions {
    pub(super) fn editor(&self, view: &Entity<Self>, active: bool) -> Div {
        let confirm = view.clone();
        let cancel = view.clone();
        row(SESSION)
            .w_full()
            .rounded(px(4.))
            .px(px(6.))
            .when(active, |v| v.bg(rgb(SELECTED)))
            .child(
                div()
                    .id("rename-session-inline")
                    .debug_selector(|| "rename-session-inline".into())
                    .flex_1()
                    .min_w_0()
                    .rounded(px(3.))
                    .border_1()
                    .border_color(rgb(ACCENT))
                    .capture_action(move |_: &gpui_component::input::Enter, _, cx| {
                        cx.stop_propagation();
                        confirm.update(cx, |this, cx| this.confirm(cx));
                    })
                    .capture_key_down(move |key: &KeyDownEvent, _, cx| {
                        if key.keystroke.key == "escape" {
                            cx.stop_propagation();
                            cancel.update(cx, |this, cx| {
                                this.vm.edit = None;
                                cx.emit(Event::Changed);
                                cx.notify();
                            });
                        }
                    })
                    .child(Input::new(&self.name).appearance(false).w_full()),
            )
    }

    pub fn agent_tabs<F: Fn(usize, &mut Context<Self>) -> AnyElement + 'static>(
        view: &Entity<Self>,
        cx: &App,
        count: usize,
        main: Option<AnyElement>,
        render_agent: F,
    ) -> impl IntoElement + use<F> {
        let sessions = view.read(cx);
        let sizes = sessions.tab_sizes.borrow().clone();
        let sizes = if sizes.len() == count {
            sizes
        } else {
            let sizes = std::rc::Rc::new(vec![size(px(158.), px(TAB)); count]);
            *sessions.tab_sizes.borrow_mut() = sizes.clone();
            sizes
        };
        row(TAB + 8.)
            .px(px(6.))
            .py(px(4.))
            .id("tabs")
            .debug_selector(|| "agent-tabs".into())
            .bg(canvas_bg())
            .children(main)
            .child(
                div().flex_1().min_w_0().h_full().child(
                    gpui_component::h_virtual_list(
                        view.clone(),
                        "tab-window",
                        sizes,
                        move |_this, range, _, cx| {
                            #[cfg(test)]
                            _this
                                .rendered_tabs
                                .set(_this.rendered_tabs.get() + range.len());
                            range.map(|i| render_agent(i, cx)).collect()
                        },
                    )
                    .track_scroll(&sessions.tab_scroll)
                    .size_full(),
                ),
            )
    }

    pub fn reveal_tab(&self, index: usize) {
        self.tab_scroll.scroll_to_item(index, ScrollStrategy::Top);
    }

    pub fn title(&self, n: i64) -> Option<&str> {
        self.vm.entry(n).map(|entry| entry.title.as_str())
    }
}
