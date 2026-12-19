//! Conversation view. Queue actions go through the coordinator.
mod queue;
mod tool_detail;
pub use queue::QueueAction;
mod model;
#[cfg(test)]
mod tests;

use crate::{
    theme::{ACCENT, AMBER, EDGE, MUTED, RAISED, SELECTED, TEXT, row},
    ui::{control, icon},
};
use agentor_protocol::SessionSnapshot;
use gpui::{prelude::*, *};
use gpui_component::{IconName, text::TextView};
use model::{Role, Row, ViewModel};

const PAGE_MESSAGES: usize = 256;

pub struct Conversation {
    vm: ViewModel,
    history: Option<SessionSnapshot>,
    activity: agentor_desktop_model::activity::Activity,
    message_start: usize,
    has_loaded_older: bool,
    scroll: ListState,
    editing: Option<queue::Editor>,
    expanded_tools: std::collections::HashSet<usize>,
    pub(crate) live_tools: std::collections::HashMap<String, [String; 2]>,
    #[cfg(test)]
    rendered_rows: usize,
}

impl Default for Conversation {
    fn default() -> Self {
        Self {
            vm: ViewModel::default(),
            history: None,
            activity: Default::default(),
            message_start: 0,
            has_loaded_older: false,
            scroll: ListState::new(0, ListAlignment::Bottom, px(240.)),
            editing: None,
            expanded_tools: Default::default(),
            live_tools: Default::default(),
            #[cfg(test)]
            rendered_rows: 0,
        }
    }
}

impl Conversation {
    pub fn activity(&mut self, data: agentor_desktop_model::activity::Activity) {
        self.activity = data;
    }

    /// Replace the transcript. Set `submitted` on acknowledgement of a local submission.
    pub fn sync(
        &mut self,
        session: Option<i64>,
        snapshot: Option<SessionSnapshot>,
        submitted: bool,
        cx: &mut Context<Self>,
    ) {
        let switched = self.vm.session != session
            || self.history.as_ref().map(|snapshot| snapshot.instance_id)
                != snapshot.as_ref().map(|snapshot| snapshot.instance_id);
        let message_count = snapshot
            .as_ref()
            .map_or(0, |snapshot| snapshot.messages.len());
        if switched {
            self.expanded_tools.clear();
            self.has_loaded_older = false;
            self.message_start = message_count.saturating_sub(PAGE_MESSAGES);
        } else {
            self.message_start = self
                .message_start
                .min(message_count.saturating_sub(PAGE_MESSAGES));
        }
        self.history = snapshot;
        self.reconcile_editor(session);
        self.sync_rows(session, submitted, switched, None, cx);
    }

    fn load_older(&mut self, cx: &mut Context<Self>) {
        if self.message_start == 0 {
            return;
        }
        self.has_loaded_older = true;
        let first_message = self.message_start;
        let old_index = self.message_row(first_message);
        self.message_start = first_message.saturating_sub(PAGE_MESSAGES);
        self.sync_rows(
            self.vm.session,
            false,
            false,
            old_index.map(|row| (first_message, row)),
            cx,
        );
    }

    fn message_row(&self, index: usize) -> Option<usize> {
        self.vm
            .rows
            .iter()
            .position(|row| matches!(row, Row::Message(n, _, _) if *n == index))
    }

    fn sync_rows(
        &mut self,
        session: Option<i64>,
        submitted: bool,
        switched: bool,
        prepend: Option<(usize, usize)>,
        cx: &mut Context<Self>,
    ) {
        let old_count = self.scroll.item_count();
        let old_offset = self.scroll.logical_scroll_top();
        let distance = self.scroll.max_offset_for_scrollbar().height
            + self.scroll.scroll_px_offset_for_scrollbar().y;
        self.vm.activity = self.activity.clone();
        let follow = self.vm.sync_window(
            session,
            self.history.clone(),
            submitted,
            distance.into(),
            self.message_start,
        );
        let count = self.vm.rows.len();
        if switched {
            self.scroll.reset(count);
        } else if let Some((message, previous)) = prepend {
            let inserted = self
                .message_row(message)
                .unwrap_or(previous)
                .saturating_sub(previous)
                .min(count);
            self.scroll.splice(0..0, inserted);
            let measured = self.scroll.item_count();
            let common = measured.min(count);
            if measured != count {
                self.scroll.splice(common..measured, count - common);
            }
        } else if old_count != count {
            // Keep prior measurements and the reader's logical position. Visible
            // rows are remeasured by GPUI even when streaming edits them in place.
            let common = old_count.min(count);
            self.scroll.splice(common..old_count, count - common);
        }
        if switched || (prepend.is_none() && (follow || old_offset.item_ix >= count)) {
            self.scroll.scroll_to(ListOffset {
                item_ix: count,
                offset_in_item: px(0.),
            });
        }
        cx.notify();
    }

    fn render_row(&self, row: usize, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let body = match &self.vm.rows[row] {
            Row::Message(index, role, text) => {
                message(*index, role, text.clone().into(), window, cx).into_any_element()
            }
            Row::Queued(position, item) => self.queue_card(*position, item, cx).into_any_element(),
            Row::Progress(status, label) | Row::Tool(status, label, _) => {
                let tool = match &self.vm.rows[row] {
                    Row::Tool(_, _, tool) => Some(tool),
                    _ => None,
                };
                use agentor_desktop_model::activity::Status;
                let (mark, color) = match status {
                    Status::Running => (None, ACCENT),
                    Status::Done => (Some("✓"), MUTED),
                    Status::Failed => (Some("Failed"), AMBER),
                    Status::Stopped => (Some("Stopped"), AMBER),
                    Status::Info => (Some("·"), MUTED),
                    Status::Queued => (Some("Queued"), ACCENT),
                };
                let header = div()
                    .flex()
                    .items_start()
                    .gap_2()
                    .py_1()
                    .px_2()
                    .text_size(px(13.))
                    .line_height(px(19.))
                    .text_color(rgb(color))
                    .when(*status == Status::Queued, |s| {
                        s.bg(rgb(RAISED)).rounded(px(5.))
                    })
                    .child(
                        div()
                            .flex_shrink_0()
                            .font_weight(FontWeight::SEMIBOLD)
                            .id(("progress", row))
                            .map(|s| match mark {
                                Some(text) => s.child(text),
                                None => s.child(crate::spinner::running(color)),
                            }),
                    )
                    .child(div().min_w_0().child(label.clone()));
                if let Some(tool) = tool {
                    let key = tool.key;
                    let expanded = self.expanded_tools.contains(&key);
                    div()
                        .child(
                            header
                                .id(("tool-toggle", key))
                                .debug_selector(|| format!("tool-toggle-{key}"))
                                .cursor_pointer()
                                .hover(|s| s.bg(rgb(RAISED)))
                                .child(if expanded { "▾" } else { "▸" })
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    if !this.expanded_tools.remove(&key) {
                                        this.expanded_tools.insert(key);
                                    }
                                    cx.notify();
                                })),
                        )
                        .when(expanded, |s| s.child(self.tool_detail(tool)))
                        .into_any_element()
                } else {
                    header.into_any_element()
                }
            }
            Row::OptionLabel(label) => div()
                .pl(px(30.))
                .py_1()
                .text_size(px(13.))
                .text_color(rgb(MUTED))
                .child(label.clone())
                .into_any_element(),
        };
        div()
            .w_full()
            .text_size(px(15.))
            .line_height(px(22.))
            .child(body)
            .into_any_element()
    }
}

impl Render for Conversation {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.message_start > 0 {
            let view = cx.weak_entity();
            self.scroll.set_scroll_handler(move |event, _, cx| {
                // GPUI holds the ListState borrow while delivering the scroll event.
                if event.visible_range.start <= 2 && event.is_scrolled {
                    let view = view.clone();
                    cx.defer(move |cx| {
                        let _ = view.update(cx, |this, cx| {
                            if this.scroll.logical_scroll_top().item_ix <= 2 {
                                this.load_older(cx);
                            }
                        });
                    });
                }
            });
        }
        let render_row = cx.processor(|this, row, window, cx| {
            #[cfg(test)]
            {
                this.rendered_rows += 1;
            }
            this.render_row(row, window, cx)
        });
        div()
            .id(("conversation", self.vm.session.unwrap_or_default() as usize))
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .when(self.message_start > 0 || self.has_loaded_older, |panel| {
                panel.child(
                    div()
                        .id("load-older")
                        .px(px(16.))
                        .py_1()
                        .text_size(px(13.))
                        .when(self.message_start > 0, |bar| {
                            bar.text_color(rgb(ACCENT))
                                .cursor_pointer()
                                .child("Load older messages")
                                .on_click(cx.listener(|this, _, _, cx| this.load_older(cx)))
                        })
                        .when(self.message_start == 0, |bar| {
                            bar.text_color(rgb(MUTED)).child("Start of conversation")
                        }),
                )
            })
            .child(
                list(self.scroll.clone(), render_row)
                    .flex_1()
                    .min_h_0()
                    .px(px(16.)),
            )
    }
}

fn copy_button(label: &'static str, text: SharedString) -> impl IntoElement {
    control(label, IconName::Copy, false).on_click(move |_, _, cx| {
        cx.write_to_clipboard(ClipboardItem::new_string(text.to_string()))
    })
}

pub struct Fork {
    pub session: i64,
    pub index: usize,
}
impl gpui::EventEmitter<Fork> for Conversation {}

fn message(
    index: usize,
    role: &Role,
    source: SharedString,
    window: &mut Window,
    cx: &mut Context<Conversation>,
) -> impl IntoElement {
    let (name, glyph) = model::author(role);
    let (background, foreground) = match role {
        Role::User => (RAISED, TEXT),
        Role::Agent => (SELECTED, ACCENT),
        Role::Question => (RAISED, AMBER),
    };
    let body = TextView::markdown(("body", index), model::markdown(&source), window, cx)
        // TextView defaults to size_full. The transcript has no fixed row height:
        // measure the wrapped content at the column width instead of inheriting 100%.
        .w_full()
        .h_auto()
        .selectable(true)
        .code_block_actions(|block, _, _| copy_button("Copy code", block.code()));
    div()
        .id(("message", index))
        .w_full()
        .min_w_0()
        .flex_shrink_0()
        .pt(px(10.))
        .pb(px(12.))
        .border_b_1()
        .border_color(rgb(EDGE))
        .child(
            row(24.)
                .mb(px(7.))
                .text_size(px(13.))
                .line_height(px(18.))
                .font_weight(FontWeight::SEMIBOLD)
                .child(
                    div()
                        .size(px(24.))
                        .rounded(px(5.))
                        .flex()
                        .items_center()
                        .justify_center()
                        .bg(rgb(background))
                        .text_color(rgb(foreground))
                        .child(icon(glyph)),
                )
                .child(
                    div()
                        .text_color(rgb(if matches!(role, Role::Question) {
                            AMBER
                        } else {
                            TEXT
                        }))
                        .child(name),
                )
                .child(div().flex_1())
                .child(
                    div()
                        .id("fork")
                        .cursor_pointer()
                        .text_color(rgb(MUTED))
                        .hover(|s| s.text_color(rgb(ACCENT)))
                        .px(px(5.))
                        .child("⑂")
                        .tooltip(|w, cx| {
                            gpui_component::tooltip::Tooltip::new("Fork from this message")
                                .build(w, cx)
                        })
                        .on_click(cx.listener(move |this, _, _, cx| {
                            if let Some(session) = this.vm.session {
                                cx.emit(Fork { session, index });
                            }
                        })),
                )
                .child(copy_button("Copy message", source)),
        )
        // Keep Markdown paint (including offscreen quotes and code) local to
        // this body even during a reflow, never over the next message's header.
        .child(div().w_full().min_w_0().overflow_hidden().child(body))
}
