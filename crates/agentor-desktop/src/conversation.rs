//! Conversation view. Queue actions go through the coordinator.
mod queue;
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

#[derive(Default)]
pub struct Conversation {
    vm: ViewModel,
    scroll: ScrollHandle,
    editing: Option<queue::Editor>,
}

impl Conversation {
    pub fn activity(&mut self, data: agentor_desktop_model::activity::Activity) {
        self.vm.activity = data;
    }

    /// Replace the transcript. Set `submitted` on acknowledgement of a local submission.
    pub fn sync(
        &mut self,
        session: Option<i64>,
        snapshot: Option<SessionSnapshot>,
        submitted: bool,
        cx: &mut Context<Self>,
    ) {
        let distance = self.scroll.max_offset().height + self.scroll.offset().y;
        self.reconcile_editor(session);
        if self.vm.sync(session, snapshot, submitted, distance.into()) {
            self.scroll.scroll_to_bottom();
        }
        cx.notify();
    }
}

impl Render for Conversation {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // GPUI consumes scroll_to_bottom on the next layout only. Markdown and
        // pane resizing can reflow the transcript without another snapshot.
        let distance = self.scroll.max_offset().height + self.scroll.offset().y;
        if ViewModel::near_bottom(distance.into()) {
            self.scroll.scroll_to_bottom();
        }
        let mut list = div()
            .id(("conversation", self.vm.session.unwrap_or_default() as usize))
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .track_scroll(&self.scroll)
            .px(px(16.))
            .text_size(px(15.))
            .line_height(px(22.));
        for (row, item) in self.vm.rows.iter().enumerate() {
            list = match item {
                Row::Message(index, role, text) => {
                    list.child(message(*index, role, text.clone().into(), window, cx))
                }
                Row::Queued(position, item) => list.child(self.queue_card(*position, item, cx)),
                Row::Progress(status, label) => {
                    use agentor_desktop_model::activity::Status;
                    let (mark, color) = match status {
                        Status::Running => (None, ACCENT),
                        Status::Done => (Some("✓"), MUTED),
                        Status::Failed => (Some("Failed"), AMBER),
                        Status::Stopped => (Some("Stopped"), AMBER),
                        Status::Info => (Some("·"), MUTED),
                        Status::Queued => (Some("Queued"), ACCENT),
                    };
                    list.child(
                        div()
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
                            .child(div().min_w_0().child(label.clone())),
                    )
                }
                Row::OptionLabel(label) => list.child(
                    div()
                        .pl(px(30.))
                        .py_1()
                        .text_size(px(13.))
                        .text_color(rgb(MUTED))
                        .child(label.clone()),
                ),
            };
        }
        list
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
