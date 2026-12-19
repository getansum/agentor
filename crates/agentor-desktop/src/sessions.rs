//! Project navigation. The sidebar is the view; the same entity also backs the
//! tab strip, toolbar and inline editor, even while the sidebar is hidden.
mod model;
mod slots;
#[cfg(test)]
mod tests;

use crate::{
    contracts::Entry,
    theme::*,
    ui::{control, icon},
};
use gpui::{prelude::*, *};
use gpui_component::{IconName, input::InputState};
use model::{Edit, ViewModel};
pub use model::{Event, Props};

pub struct Sessions {
    vm: ViewModel,
    name: Entity<InputState>,
}

impl EventEmitter<Event> for Sessions {}

impl Sessions {
    pub fn new(props: Props, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let name = cx.new(|cx| InputState::new(window, cx).placeholder("Session title"));
        Self {
            vm: ViewModel::new(props),
            name,
        }
    }

    /// Pass `Some(success)` once for a completed request (including failed
    /// delivery), `None` for intermediate updates. This never emits events.
    pub fn sync(&mut self, props: Props, ack: Option<bool>, cx: &mut Context<Self>) {
        let mut props = props;
        props.groups = std::mem::take(&mut self.vm.props.groups);
        self.vm.sync(props, ack);
        cx.notify();
    }

    pub fn set_groups(
        &mut self,
        groups: Vec<agentor_desktop_model::sessions::Group>,
        cx: &mut Context<Self>,
    ) {
        if self.vm.props.groups != groups {
            self.vm.props.groups = groups;
            cx.notify();
        }
    }

    pub fn open_tabs(&self) -> &[i64] {
        &self.vm.props.tabs
    }
    pub fn editing(&self) -> bool {
        self.vm.edit.is_some()
    }

    fn begin(&mut self, edit: Edit, window: &mut Window, cx: &mut Context<Self>) {
        let Some(title) = self.vm.begin(edit) else {
            return;
        };
        self.name
            .update(cx, |field, cx| field.set_value(title, window, cx));
        cx.emit(Event::Changed);
        cx.notify();
    }

    fn confirm_delete(
        &self,
        path: std::path::PathBuf,
        number: i64,
        title: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.vm.props.pending {
            return;
        }
        let answer = window.prompt(
            PromptLevel::Warning,
            &format!("Delete session #{number} “{title}”?"),
            Some(&format!("Folder: {}\nRunning work will stop and queued messages will be cancelled. Session history will be permanently deleted.", path.display())),
            &["Cancel", "Delete"], cx,
        );
        cx.spawn(async move |view, cx| {
            if matches!(answer.await, Ok(1)) {
                let _ = view.update(cx, |_, cx| cx.emit(Event::Delete(path, number)));
            }
        })
        .detach();
    }

    fn confirm(&self, cx: &mut Context<Self>) {
        if let Some(event) = self.vm.confirm(&self.name.read(cx).value()) {
            cx.emit(event);
        }
    }

    pub fn select(&mut self, n: i64, cx: &mut Context<Self>) {
        if let Some(event) = self.vm.select(n) {
            cx.emit(event);
            cx.notify();
        }
    }
}

fn activity(entry: &Entry) -> Div {
    if entry.waiting {
        div().text_color(rgb(AMBER)).child("?")
    } else if entry.busy {
        div().child(crate::spinner::running(ACCENT))
    } else {
        div()
    }
}

impl Render for Sessions {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let props = &self.vm.props;
        let mut list = div()
            .id("session-list")
            .flex_1()
            .min_h_0()
            .overflow_y_scroll();
        for (group_index, group) in props.groups.iter().enumerate() {
            let path = group.directory.clone();
            let active_group = path == props.directory;
            let mut section =
                div().id(("folder", group_index)).w_full().child(
                    row(40.)
                        .id("folder-heading")
                        .cursor_pointer()
                        .px(px(6.))
                        .text_color(rgb(if active_group { ACCENT } else { MUTED }))
                        .child(icon(IconName::FolderOpen))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .truncate()
                                .child(group.label.clone()),
                        )
                        .on_click(cx.listener(move |_, _, _, cx| {
                            cx.emit(Event::Activate(path.clone(), None))
                        })),
                );
            let entries = if active_group {
                &props.entries
            } else {
                &group.entries
            };
            for entry in entries {
                let n = entry.number;
                let active = active_group && props.current == Some(n);
                let path = group.directory.clone();
                let select = move |this: &mut Self, cx: &mut Context<Self>| {
                    if active_group {
                        this.select(n, cx);
                    } else {
                        cx.emit(Event::Activate(path.clone(), Some(n)));
                    }
                };
                let enter = select.clone();
                let path = group.directory.clone();
                let title = entry.title.clone();
                section = section.child(
                    row(SESSION)
                        .id(("session", n as usize))
                        .w_full()
                        .rounded(px(4.))
                        .px(px(6.))
                        .when(active, |v| v.bg(rgb(SELECTED)))
                        .when(!active, |v| v.hover(|s| s.bg(rgb(RAISED))))
                        .active(|s| s.bg(rgb(FOCUS)))
                        .child(
                            row(SESSION - 2.)
                                .flex_1()
                                .min_w_0()
                                .id("select")
                                .focusable()
                                .tab_index(0)
                                .rounded(px(3.))
                                .border_1()
                                .border_color(transparent_black())
                                .focus(|s| s.border_color(rgb(ACCENT)))
                                .cursor_pointer()
                                .child(
                                    div()
                                        .text_color(rgb(if active { ACCENT } else { DIM }))
                                        .child(format!("#{n}")),
                                )
                                .child(div().min_w_0().truncate().child(entry.title.clone()))
                                .on_key_down(cx.listener(move |this, key: &KeyDownEvent, _, cx| {
                                    if key.keystroke.key == "enter" {
                                        enter(this, cx);
                                        cx.stop_propagation();
                                    }
                                }))
                                .on_click(cx.listener(move |this, _, _, cx| select(this, cx))),
                        )
                        .child(activity(entry))
                        .child(control("Delete session", IconName::Delete, false).on_click(
                            cx.listener(move |this, _, w, cx| {
                                this.confirm_delete(path.clone(), n, &title, w, cx)
                            }),
                        )),
                );
            }
            list = list.child(section);
        }
        div()
            .size_full()
            .flex()
            .flex_col()
            .px(px(10.))
            .border_r_1()
            .border_color(rgb(EDGE))
            .child(
                row(HEADER)
                    .child(heading().flex_1().min_w_0().truncate().child("Sessions"))
                    .when(props.current.is_some(), |s| {
                        s.child(
                            div()
                                .id("rename")
                                .cursor_pointer()
                                .child("Rename")
                                .on_click(
                                    cx.listener(|this, _, w, cx| this.begin(Edit::Rename, w, cx)),
                                ),
                        )
                    })
                    .child(
                        control("Hide sessions", IconName::PanelLeft, false)
                            .on_click(cx.listener(|_, _, _, cx| cx.emit(Event::Toggle))),
                    ),
            )
            .child(
                row(SESSION)
                    .id("new-session")
                    .focusable()
                    .tab_index(0)
                    .border_1()
                    .border_color(transparent_black())
                    .focus(|s| s.border_color(rgb(ACCENT)))
                    .active(|s| s.bg(rgb(FOCUS)))
                    .on_key_down(cx.listener(|this, key: &KeyDownEvent, w, cx| {
                        if key.keystroke.key == "enter" {
                            this.begin(Edit::Create, w, cx);
                            cx.stop_propagation();
                        }
                    }))
                    .cursor_pointer()
                    .rounded(px(4.))
                    .bg(rgb(RAISED))
                    .hover(|s| s.bg(rgb(SELECTED)))
                    .px(px(8.))
                    .child(icon(IconName::Plus))
                    .child("New session")
                    .on_click(cx.listener(|this, _, w, cx| this.begin(Edit::Create, w, cx))),
            )
            .children(self.editor(&cx.entity()))
            .child(
                row(40.)
                    .px(px(6.))
                    .text_color(rgb(MUTED))
                    .child(
                        control("Add folder", IconName::FolderOpen, false)
                            .on_click(cx.listener(|_, _, _, cx| cx.emit(Event::PickFolder))),
                    )
                    .child(
                        div()
                            .flex_1()
                            .child("Add folder")
                            .cursor_pointer()
                            .id("add-folder")
                            .on_click(cx.listener(|_, _, _, cx| cx.emit(Event::PickFolder))),
                    ),
            )
            .child(list)
    }
}
