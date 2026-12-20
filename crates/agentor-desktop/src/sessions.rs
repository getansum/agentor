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
    catalogue: ListState,
    tab_scroll: gpui_component::VirtualListScrollHandle,
    tab_sizes: std::cell::RefCell<std::rc::Rc<Vec<Size<Pixels>>>>,
    // Exclusive end of each folder's heading + entries. No flattened copy of the entries.
    group_ends: Vec<usize>,
    #[cfg(test)]
    rendered_rows: usize,
    #[cfg(test)]
    rendered_tabs: std::cell::Cell<usize>,
}

impl EventEmitter<Event> for Sessions {}

impl Sessions {
    pub fn new(props: Props, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let name = cx.new(|cx| InputState::new(window, cx).placeholder("Session title"));
        let mut view = Self {
            vm: ViewModel::new(props),
            name,
            catalogue: ListState::new(0, ListAlignment::Top, px(160.)),
            tab_scroll: gpui_component::VirtualListScrollHandle::new(),
            tab_sizes: Default::default(),
            group_ends: Vec::new(),
            #[cfg(test)]
            rendered_rows: 0,
            #[cfg(test)]
            rendered_tabs: Default::default(),
        };
        view.sync_catalogue();
        view
    }

    fn sync_catalogue(&mut self) {
        let props = &self.vm.props;
        self.group_ends.clear();
        let mut count = 0;
        for group in &props.groups {
            count += 1 + props.catalogue_entries(group).len();
            self.group_ends.push(count);
        }
        let previous = self.catalogue.item_count();
        if previous != count {
            // Preserve the scroll position on snapshots, including status-only updates.
            // GPUI remeasures visible rows when a folder heading changes position.
            let shared = previous.min(count);
            self.catalogue.splice(shared..previous, count - shared);
        }
    }

    /// Pass `Some(success)` once for a completed request (including failed
    /// delivery), `None` for intermediate updates. This never emits events.
    pub fn sync(&mut self, props: Props, ack: Option<bool>, cx: &mut Context<Self>) {
        let mut props = props;
        props.groups = std::mem::take(&mut self.vm.props.groups);
        let previous = &self.vm.props;
        let catalogue_changed = props.entries.len() != previous.entries.len()
            || props.directory != previous.directory
            || props.awaiting_snapshot() != previous.awaiting_snapshot();
        self.vm.sync(props, ack);
        if catalogue_changed {
            self.sync_catalogue();
        }
        cx.notify();
    }

    pub fn set_groups(
        &mut self,
        groups: Vec<agentor_desktop_model::sessions::Group>,
        cx: &mut Context<Self>,
    ) {
        if self.vm.props.groups != groups {
            self.vm.props.groups = groups;
            self.sync_catalogue();
            cx.notify();
        }
    }

    pub(super) fn catalogue_offset(&self) -> gpui::ListOffset {
        self.catalogue.logical_scroll_top()
    }

    pub(super) fn scroll_catalogue_to(&self, offset: gpui::ListOffset) {
        self.catalogue.scroll_to(offset);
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

    fn confirm_remove_folder(
        path: std::path::PathBuf,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let answer = window.prompt(
            PromptLevel::Warning,
            "Remove folder from Desktop?",
            Some(&format!(
                "{}\nAny running work in this folder will stop and unsent drafts will be discarded. Project files and saved session history will stay on disk.",
                path.display()
            )),
            &["Cancel", "Remove"],
            cx,
        );
        cx.spawn(async move |view, cx| {
            if matches!(answer.await, Ok(1)) {
                let _ = view.update(cx, |_, cx| cx.emit(Event::RemoveFolder(path)));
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

impl Sessions {
    fn catalogue_row(&mut self, index: usize, cx: &mut Context<Self>) -> AnyElement {
        #[cfg(test)]
        {
            self.rendered_rows += 1;
        }
        let props = &self.vm.props;
        let group_index = self.group_ends.partition_point(|&end| end <= index);
        let start = if group_index == 0 {
            0
        } else {
            self.group_ends[group_index - 1]
        };
        let group = &props.groups[group_index];
        let active_group = group.directory == props.directory;
        let cell = if index == start {
            let path = group.directory.clone();
            let heading_path = path.clone();
            let plus_path = path.clone();
            let remove_path = path.clone();

            row(40.)
                .id("folder-heading")
                .group("folder-row")
                .px(px(6.))
                .text_color(rgb(if active_group { ACCENT } else { MUTED }))
                .child(
                    row(40.)
                        .id("open-folder")
                        .debug_selector(|| "open-folder".into())
                        .focusable()
                        .tab_index(0)
                        .rounded(px(3.))
                        .border_1()
                        .border_color(transparent_black())
                        .focus(|s| s.border_color(rgb(ACCENT)))
                        .flex_1()
                        .min_w_0()
                        .cursor_pointer()
                        .child(icon(IconName::FolderOpen))
                        .child(div().min_w_0().truncate().child(group.label.clone()))
                        .on_key_down(cx.listener(move |_, key: &KeyDownEvent, _, cx| {
                            if key.keystroke.key == "enter" {
                                cx.emit(Event::NewSession(heading_path.clone()));
                                cx.stop_propagation();
                            }
                        }))
                        .on_click(
                            cx.listener(move |_, _, _, cx| {
                                cx.emit(Event::NewSession(path.clone()))
                            }),
                        ),
                )
                .child(
                    div()
                        .id("folder-actions")
                        .flex()
                        .items_center()
                        .invisible()
                        .group_hover("folder-row", |s| s.visible())
                        .child(div().debug_selector(|| "new-folder-session".into()).child(
                            control("New session", IconName::Plus, false).on_click(cx.listener(
                                move |_, _, _, cx| cx.emit(Event::NewSession(plus_path.clone())),
                            )),
                        ))
                        .child(div().debug_selector(|| "remove-folder".into()).child(
                            control("Remove folder", IconName::Delete, false).on_click(
                                cx.listener(move |_, _, w, cx| {
                                    Self::confirm_remove_folder(remove_path.clone(), w, cx)
                                }),
                            ),
                        )),
                )
                .into_any_element()
        } else {
            let entry = &props.catalogue_entries(group)[index - start - 1];
            let n = entry.number;
            let rename = Edit::Rename(group.directory.clone(), n);
            if self.vm.edit.as_ref() == Some(&rename) {
                return div()
                    .id(("folder", group_index))
                    .w_full()
                    .children(self.editor(&cx.entity()))
                    .into_any_element();
            }
            let active = active_group && props.current == Some(n);
            let path = group.directory.clone();
            let live_group = active_group && !props.awaiting_snapshot();
            let select = move |this: &mut Self, cx: &mut Context<Self>| {
                if live_group {
                    this.select(n, cx);
                } else {
                    cx.emit(Event::OpenSaved(path.clone(), n));
                }
            };
            let enter = select.clone();
            let path = group.directory.clone();
            let title = entry.title.clone();
            row(SESSION)
                .id(("session", n as usize))
                .group("session-row")
                .relative()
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
                        .child(div().min_w_0().truncate().child(entry.title.clone()))
                        .on_key_down(cx.listener(move |this, key: &KeyDownEvent, _, cx| {
                            if key.keystroke.key == "enter" {
                                enter(this, cx);
                                cx.stop_propagation();
                            }
                        }))
                        .on_click(cx.listener(move |this, _, _, cx| select(this, cx))),
                )
                .when(entry.busy || entry.waiting, |row| {
                    // GPUI resolves group hover at paint time, so keep both positions laid out.
                    row.child(
                        div()
                            .id("activity-with-actions")
                            .invisible()
                            .group_hover("session-row", |s| s.visible())
                            .child(
                                activity(entry).debug_selector(|| "activity-with-actions".into()),
                            ),
                    )
                    .child(
                        div()
                            .id("activity-at-edge")
                            .absolute()
                            .right(px(6.))
                            .top_0()
                            .bottom_0()
                            .flex()
                            .items_center()
                            .group_hover("session-row", |s| s.invisible())
                            .child(activity(entry).debug_selector(|| "activity-at-edge".into())),
                    )
                })
                .child(
                    div()
                        .id("session-actions")
                        .debug_selector(|| "session-actions".into())
                        .flex()
                        .items_center()
                        .invisible()
                        .group_hover("session-row", |s| s.visible())
                        .child(crate::assets::edit_button("Rename session").on_click(
                            cx.listener(move |this, _, w, cx| this.begin(rename.clone(), w, cx)),
                        ))
                        .child(control("Delete session", IconName::Delete, false).on_click(
                            cx.listener(move |this, _, w, cx| {
                                this.confirm_delete(path.clone(), n, &title, w, cx)
                            }),
                        )),
                )
                .into_any_element()
        };
        div()
            .id(("folder", group_index))
            .w_full()
            .child(cell)
            .into_any_element()
    }
}

impl Render for Sessions {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let render_row = cx.processor(|this, index, _, cx| this.catalogue_row(index, cx));
        let list = list(self.catalogue.clone(), render_row).flex_1().min_h_0();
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
                    .child(
                        control("Hide sessions", IconName::PanelLeft, false)
                            .on_click(cx.listener(|_, _, _, cx| cx.emit(Event::Toggle))),
                    ),
            )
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
