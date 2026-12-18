//! Elements placed outside the navigator by the host.
use super::{Edit, Event, Sessions, activity};
use crate::{theme::*, ui::control};
use gpui::{prelude::*, *};
use gpui_component::IconName;
use gpui_component::{button::Button, input::Input};

trait Label {
    fn label(self) -> &'static str;
}
impl Label for Edit {
    fn label(self) -> &'static str {
        match self {
            Self::Create => "New session",
            Self::Fork => "Fork",
            Self::Rename => "Rename",
            Self::Delete(_) => "Delete",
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
    pub fn editor(view: &Entity<Self>, cx: &App) -> Option<Div> {
        let this = view.read(cx);
        let edit = this.vm.edit?;
        let mut content = div().flex_1().min_w_0();
        if let Edit::Delete(n) = edit {
            let title = this.vm.entry(n).map_or("", |e| e.title.as_str());
            content = content
                .text_color(rgb(AMBER))
                .truncate()
                .child(format!("Delete #{n} {title}?"));
        } else {
            let editor = view.clone();
            content = content
                .capture_action(move |_: &gpui_component::input::Enter, _, cx| {
                    cx.stop_propagation();
                    editor.update(cx, |this, cx| this.confirm(cx));
                })
                .child(Input::new(&this.name));
        }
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
        let vm = &view.read(cx).vm;
        let mut bar = row(TAB).id("tabs").bg(rgb(PANEL)).overflow_x_scroll();
        for &n in &vm.props.tabs {
            let Some(entry) = vm.entry(n) else { continue };
            bar = bar.child(
                row(TAB)
                    .id(("tab", n as usize))
                    .px(px(6.))
                    .when(vm.props.current == Some(n), |s| {
                        s.bg(rgb(CANVAS)).border_t_1().border_color(rgb(ACCENT))
                    })
                    .child(activity(entry))
                    .child(
                        div()
                            .id("select")
                            .cursor_pointer()
                            .max_w(px(160.))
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
                    ))),
            );
        }
        bar
    }

    pub fn toolbar(view: &Entity<Self>, cx: &App) -> Div {
        row(HEADER)
            .px(px(12.))
            .border_b_1()
            .border_color(rgb(EDGE))
            .child(
                heading()
                    .flex_1()
                    .truncate()
                    .child(view.read(cx).vm.title()),
            )
            .child(
                Button::new("rename")
                    .label("Rename")
                    .on_click(click(view, |this, w, cx| this.begin(Edit::Rename, w, cx))),
            )
            .child(
                Button::new("fork")
                    .label("Fork")
                    .on_click(click(view, |this, w, cx| this.begin(Edit::Fork, w, cx))),
            )
            .child(
                control("New session", IconName::Plus, false)
                    .on_click(click(view, |this, w, cx| this.begin(Edit::Create, w, cx))),
            )
    }
}
