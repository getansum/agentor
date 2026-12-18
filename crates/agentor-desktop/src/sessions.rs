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
        self.vm.sync(props, ack);
        cx.notify();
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

    fn confirm(&self, cx: &mut Context<Self>) {
        if let Some(event) = self.vm.confirm(&self.name.read(cx).value()) {
            cx.emit(event);
        }
    }

    fn select(&mut self, n: i64, cx: &mut Context<Self>) {
        if let Some(event) = self.vm.select(n) {
            cx.emit(event);
            cx.notify();
        }
    }
}

fn activity(entry: &Entry) -> Div {
    div()
        .text_color(rgb(if entry.waiting { AMBER } else { ACCENT }))
        .child(if entry.waiting {
            "?"
        } else if entry.busy {
            "●"
        } else {
            ""
        })
}

impl Render for Sessions {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let props = &self.vm.props;
        let project = model::project_name(&props.directory);
        let mut list = div()
            .id("session-list")
            .flex_1()
            .min_h_0()
            .overflow_y_scroll();
        for entry in &props.entries {
            let n = entry.number;
            let active = props.current == Some(n);
            list = list.child(
                row(SESSION)
                    .id(("session", n as usize))
                    .w_full()
                    .rounded(px(4.))
                    .px(px(6.))
                    .when(active, |v| v.bg(rgb(SELECTED)))
                    .hover(|s| s.bg(rgb(RAISED)))
                    .active(|s| s.bg(rgb(FOCUS)))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .id("select")
                            .cursor_pointer()
                            .truncate()
                            .child(format!("#{n}  {}", entry.title))
                            .on_click(cx.listener(move |this, _, _, cx| this.select(n, cx))),
                    )
                    .child(activity(entry))
                    .when(!active && !entry.busy, |v| {
                        v.child(control("Delete session", IconName::Delete, false).on_click(
                            cx.listener(move |this, _, w, cx| this.begin(Edit::Delete(n), w, cx)),
                        ))
                    }),
            );
        }
        let mut nav = div()
            .size_full()
            .flex()
            .flex_col()
            .px(px(10.))
            .border_r_1()
            .border_color(rgb(EDGE))
            .child(
                row(HEADER)
                    .child(icon(IconName::FolderOpen))
                    .child(heading().flex_1().truncate().child(project))
                    .child(
                        control("Hide sessions", IconName::PanelLeft, false)
                            .on_click(cx.listener(|_, _, _, cx| cx.emit(Event::Toggle))),
                    ),
            )
            .child(
                row(SESSION)
                    .id("new-session")
                    .cursor_pointer()
                    .rounded(px(4.))
                    .bg(rgb(RAISED))
                    .hover(|s| s.bg(rgb(SELECTED)))
                    .px(px(8.))
                    .child(icon(IconName::Plus))
                    .child("New session")
                    .on_click(cx.listener(|this, _, w, cx| this.begin(Edit::Create, w, cx))),
            )
            .child(
                row(40.)
                    .px(px(6.))
                    .text_color(rgb(MUTED))
                    .child("Sessions")
                    .child(div().flex_1())
                    .child(control("Refresh sessions", IconName::Redo, false).on_click(
                        cx.listener(|this, _, _, cx| {
                            if !this.vm.props.pending {
                                cx.emit(Event::Refresh);
                            }
                        }),
                    )),
            )
            .child(list);
        if !props.recent.is_empty() {
            nav = nav.child(row(SESSION).text_color(rgb(DIM)).child("Recent projects"));
        }
        for (i, path) in props.recent.iter().enumerate() {
            let path = path.clone();
            nav = nav.child(
                div()
                    .id(("recent", i))
                    .cursor_pointer()
                    .py(px(4.))
                    .truncate()
                    .child(path.display().to_string())
                    .hover(|s| s.text_color(rgb(ACCENT)))
                    .on_click(
                        cx.listener(move |_, _, _, cx| cx.emit(Event::OpenProject(path.clone()))),
                    ),
            );
        }
        nav.child(
            row(CONTROL)
                .border_t_1()
                .border_color(rgb(EDGE))
                .text_color(rgb(DIM))
                .child(icon(IconName::Folder))
                .child(
                    div()
                        .font_family("Lilex")
                        .truncate()
                        .child(props.directory.display().to_string()),
                ),
        )
    }
}
