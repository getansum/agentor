//! Elements placed outside the navigator by the host.
use super::{Edit, Event, Sessions, activity};
use crate::{theme::*, ui::control};
use gpui::{prelude::*, *};
use gpui_component::IconName;
use gpui_component::{button::Button, input::Input};

trait Label {
    fn label(&self) -> &'static str;
}
impl Label for Edit {
    fn label(&self) -> &'static str {
        match self {
            Self::Create => "New session",
            Self::Rename(..) => "Rename",
        }
    }
}

fn click(
    view: &Entity<Sessions>,
    f: impl Fn(&mut Sessions, &mut Window, &mut Context<Sessions>) + 'static,
) -> impl Fn(&ClickEvent, &mut Window, &mut App) + 'static {
    let view = view.clone();
    move |_, w, cx| view.update(cx, |this, cx| f(this, w, cx))
}

impl Sessions {
    pub(super) fn editor(&self, view: &Entity<Self>) -> Option<Div> {
        let this = self;
        let edit = this.vm.edit.as_ref()?;
        let editor = view.clone();
        let content = div()
            .flex_1()
            .min_w_0()
            .capture_action(move |_: &gpui_component::input::Enter, _, cx| {
                cx.stop_propagation();
                editor.update(cx, |this, cx| this.confirm(cx));
            })
            .child(Input::new(&this.name));
        Some(
            row(44.)
                .px(px(8.))
                .child(content)
                .child(
                    Button::new("confirm")
                        .label(edit.label())
                        .on_click(click(view, |this, _, cx| this.confirm(cx))),
                )
                .child(control("Cancel", IconName::Close, false).on_click(click(
                    view,
                    |this, _, cx| {
                        this.vm.edit = None;
                        cx.emit(Event::Changed);
                        cx.notify();
                    },
                ))),
        )
    }

    pub fn tabs(view: &Entity<Self>, cx: &App) -> impl IntoElement + use<> {
        let sessions = view.read(cx);
        let count = sessions.vm.props.tabs.len();
        let sizes = sessions.tab_sizes.borrow().clone();
        let sizes = if sizes.len() == count {
            sizes
        } else {
            let sizes = std::rc::Rc::new(vec![size(px(210.), px(TAB)); count]);
            *sessions.tab_sizes.borrow_mut() = sizes.clone();
            sizes
        };
        row(TAB).id("tabs").bg(rgb(PANEL)).when(count > 0, |bar| {
            bar.child(
                gpui_component::h_virtual_list(
                    view.clone(),
                    "tab-window",
                    sizes,
                    |this, range, _, cx| {
                        let view = cx.entity();
                        range
                            .filter_map(|i| this.vm.props.tabs.get(i))
                            .map(|&n| this.tab(&view, n))
                            .collect()
                    },
                )
                .track_scroll(&sessions.tab_scroll)
                .size_full(),
            )
        })
    }

    fn tab(&self, view: &Entity<Self>, n: i64) -> AnyElement {
        #[cfg(test)]
        self.rendered_tabs.set(self.rendered_tabs.get() + 1);
        let vm = &self.vm;
        let Some(entry) = vm.entry(n) else {
            return div().into_any_element();
        };
        let target = view.clone();
        row(TAB)
            .w_full()
            .id(("tab", n as usize))
            .px(px(6.))
            .when(vm.props.current != Some(n), |s| {
                s.text_color(rgb(MUTED)).hover(|s| s.bg(rgb(RAISED)))
            })
            .active(|s| s.bg(rgb(SELECTED)))
            .when(vm.props.current == Some(n), |s| {
                s.bg(rgb(CANVAS)).border_t_1().border_color(rgb(ACCENT))
            })
            .child(activity(entry))
            .child(
                div()
                    .id("select")
                    .focusable()
                    .tab_index(0)
                    .border_1()
                    .border_color(transparent_black())
                    .rounded(px(3.))
                    .focus(|s| s.border_color(rgb(ACCENT)))
                    .on_key_down(move |key, _, cx| {
                        if key.keystroke.key == "enter" {
                            target.update(cx, |this, cx| this.select(n, cx));
                            cx.stop_propagation();
                        }
                    })
                    .cursor_pointer()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .child(format!("#{n} {}", entry.title))
                    .on_click(click(view, move |this, _, cx| this.select(n, cx))),
            )
            .child(control("Close tab", IconName::Close, false).on_click(click(
                view,
                move |this, _, cx| {
                    if let Some(event) = this.vm.close(n) {
                        cx.emit(event);
                        cx.notify();
                    }
                },
            )))
            .into_any_element()
    }
}
