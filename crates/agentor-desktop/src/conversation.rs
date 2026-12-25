//! Conversation view. Queue actions go through the coordinator.
mod changes;
mod images;
mod queue;
mod sources;
mod syntax;
mod terminal;
mod tool_detail;
mod tool_row;
pub use queue::QueueAction;
mod markdown;
mod model;
mod reveal;
#[cfg(test)]
mod tests;

use crate::{
    theme::{ACCENT, AMBER, EDGE, MUTED, RAISED, SELECTED, TEXT, row},
    ui::{control, icon},
};
use agentor_desktop_model::conversation::RecoveryNotice;
use agentor_protocol::{RecordSeq, SessionView, TextState, TranscriptEntry, TranscriptItem};
use gpui::{prelude::*, *};
use gpui_component::IconName;
use model::{Role, Row, ViewModel};
use std::collections::{HashMap, HashSet};

const PAGE_ENTRIES: usize = 256;
/// A pending question is not a transcript entry: no record has this position.
const QUESTION: RecordSeq = RecordSeq(u64::MAX);

pub struct Conversation {
    vm: ViewModel,
    history: Option<SessionView>,
    recovery: RecoveryNotice,
    error: Option<String>,
    pub(crate) media_root: Option<std::path::PathBuf>,
    activity: agentor_desktop_model::activity::Activity,
    /// The first transcript entry shown; earlier ones are loaded on demand.
    first_entry: usize,
    has_loaded_older: bool,
    scroll: ListState,
    editing: Option<queue::Editor>,
    worker_controls: Option<bool>,
    /// Calls and reasoning the user opened; collapsed by default.
    expanded: HashSet<RecordSeq>,
    /// Groups of reads, by their first call.
    expanded_reads: HashSet<RecordSeq>,
    pub(crate) live_tools: HashMap<String, [String; 2]>,
    reveal: reveal::Reveal,
    #[cfg(test)]
    rendered_rows: usize,
}

impl Default for Conversation {
    fn default() -> Self {
        Self {
            vm: ViewModel::default(),
            history: None,
            recovery: RecoveryNotice::default(),
            error: None,
            reveal: Default::default(),
            media_root: None,
            activity: Default::default(),
            first_entry: 0,
            has_loaded_older: false,
            scroll: ListState::new(0, ListAlignment::Bottom, px(240.)),
            editing: None,
            worker_controls: None,
            expanded: Default::default(),
            expanded_reads: Default::default(),
            live_tools: Default::default(),
            #[cfg(test)]
            rendered_rows: 0,
        }
    }
}

impl Conversation {
    pub fn set_worker_controls(&mut self, enabled: bool) {
        self.worker_controls = Some(enabled);
        if !enabled {
            self.editing = None;
        }
    }

    pub fn activity(&mut self, data: agentor_desktop_model::activity::Activity) {
        self.activity = data;
    }

    /// Set the saved-session notice before syncing the matching transcript.
    pub fn set_recovery(&mut self, recovery: RecoveryNotice) {
        self.recovery = recovery;
    }

    /// Set the current transient error before syncing the matching session.
    pub fn set_error(&mut self, error: Option<String>) {
        self.error = error;
    }

    #[cfg(test)]
    pub(crate) fn current_error(&self) -> Option<&str> {
        self.error.as_deref()
    }

    #[cfg(test)]
    pub(crate) fn current_recovery(&self) -> RecoveryNotice {
        self.recovery
    }

    /// Replace the transcript. Set `submitted` on acknowledgement of a local submission.
    pub fn sync(
        &mut self,
        session: Option<i64>,
        view: Option<SessionView>,
        submitted: bool,
        cx: &mut Context<Self>,
    ) {
        let instance = |view: Option<&SessionView>| view.map(|view| view.state.instance_id);
        let switched = self.vm.session != session
            || instance(self.history.as_ref()) != instance(view.as_ref());
        let last_page = view
            .as_ref()
            .map_or(0, |view| view.transcript.entries().len())
            .saturating_sub(PAGE_ENTRIES);
        if switched {
            self.editing = None;
            self.expanded.clear();
            self.expanded_reads.clear();
            self.has_loaded_older = false;
            self.first_entry = last_page;
        } else {
            self.first_entry = self.first_entry.min(last_page);
        }
        self.reveal.receive(view.as_ref(), switched);
        self.history = view;
        self.schedule_reveal(cx);
        self.reconcile_editor(session);
        self.sync_rows(session, submitted, switched, false, cx);
    }

    fn load_older(&mut self, cx: &mut Context<Self>) {
        if self.first_entry == 0 {
            return;
        }
        self.has_loaded_older = true;
        self.first_entry = self.first_entry.saturating_sub(PAGE_ENTRIES);
        self.sync_rows(self.vm.session, false, false, true, cx);
    }

    fn sync_rows(
        &mut self,
        session: Option<i64>,
        submitted: bool,
        switched: bool,
        prepend: bool,
        cx: &mut Context<Self>,
    ) {
        let old_count = self.scroll.item_count();
        let old_offset = self.scroll.logical_scroll_top();
        let distance = self.scroll.max_offset_for_scrollbar().height
            + self.scroll.scroll_px_offset_for_scrollbar().y;
        self.vm.activity = self.activity.clone();
        let follow = self.vm.sync_window(
            session,
            self.history.as_ref(),
            submitted,
            distance.into(),
            self.first_entry,
        );
        let count = self.vm.rows.len();
        if switched {
            self.scroll.reset(count);
        } else if prepend {
            // The rows that were there keep their measurements and position.
            self.scroll.splice(0..0, count.saturating_sub(old_count));
            let measured = self.scroll.item_count();
            if measured > count {
                self.scroll.splice(count..measured, 0);
            }
        } else if old_count != count {
            // Keep prior measurements and the reader's logical position. Visible
            // rows are remeasured by GPUI even when streaming edits them in place.
            let common = old_count.min(count);
            self.scroll.splice(common..old_count, count - common);
        }
        if switched || (!prepend && (follow || old_offset.item_ix >= count)) {
            self.scroll.scroll_to(ListOffset {
                item_ix: count,
                offset_in_item: px(0.),
            });
        }
        cx.notify();
    }

    fn render_row(&self, row: usize, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let body = match &self.vm.rows[row] {
            Row::Thinking(entry) => self.thinking_block(entry, cx).into_any_element(),
            Row::Message(entry) => self.entry(entry, window, cx),
            Row::Question(text) => self.message(
                QUESTION,
                Role::Question,
                text.clone(),
                None,
                None,
                window,
                cx,
            ),
            Row::Queued(position, item) => self.queue_card(*position, item, cx).into_any_element(),
            Row::Subagent(status, id, label) => {
                let id = id.clone();
                crate::theme::row(28.)
                    .id(("subagent", row))
                    .text_color(rgb(MUTED))
                    .text_size(px(13.))
                    .when(
                        *status == agentor_desktop_model::activity::Status::Running,
                        |s| s.child(crate::spinner::running(ACCENT)),
                    )
                    .child(div().min_w_0().truncate().child(label.clone()))
                    .child(crate::assets::chat_button().on_click(cx.listener(
                        move |_, _, _, cx| {
                            cx.emit(OpenSubagent(id.clone()));
                        },
                    )))
                    .into_any_element()
            }
            Row::Reads(group) => self.read_group(group, window, cx).into_any_element(),
            Row::Tool(status, tool) => self.tool_row(tool, *status, window, cx).into_any_element(),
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
                div()
                    .flex()
                    .items_center()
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
                    .child(div().min_w_0().child(label.clone()))
                    .into_any_element()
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

    fn entry(
        &self,
        entry: &TranscriptEntry,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let (role, text, images, accepted) = match &entry.item {
            TranscriptItem::User { text, images } => (Role::User, text.as_str(), &images[..], true),
            TranscriptItem::Agent { text, state } => match state {
                TextState::Streaming => (
                    Role::Agent,
                    self.reveal.visible(entry.seq, text),
                    &[][..],
                    false,
                ),
                TextState::Complete => (Role::Agent, text.as_str(), &[][..], true),
                TextState::Partial => (Role::Interrupted, text.as_str(), &[][..], false),
            },
            _ => return div().into_any_element(),
        };
        let previews = (!images.is_empty())
            .then(|| images::previews(self.media_root.as_deref(), images, window, cx));
        // Only a message of the history can end a fork.
        let fork = (accepted && self.worker_controls.is_none()).then_some(entry.last);
        self.message(entry.seq, role, text.to_owned(), previews, fork, window, cx)
    }

    fn recovery_summary(&self) -> Option<String> {
        self.history.as_ref().and_then(|_| self.recovery.summary())
    }
}

impl Render for Conversation {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.first_entry > 0 {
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
        let recovery = self.recovery_summary();
        div()
            .id(("conversation", self.vm.session.unwrap_or_default() as usize))
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .when(self.first_entry > 0 || self.has_loaded_older, |panel| {
                panel.child(
                    div()
                        .id("load-older")
                        .px(px(16.))
                        .py_1()
                        .text_size(px(13.))
                        .when(self.first_entry > 0, |bar| {
                            bar.text_color(rgb(ACCENT))
                                .cursor_pointer()
                                .child("Load older messages")
                                .on_click(cx.listener(|this, _, _, cx| this.load_older(cx)))
                        })
                        .when(self.first_entry == 0, |bar| {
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
            .when(self.error.is_some() || recovery.is_some(), |panel| {
                let error = self.error.clone();
                panel.child(
                    div()
                        .id("conversation-error")
                        .debug_selector(|| "conversation-error".into())
                        .mx(px(16.))
                        .my_2()
                        .max_h(px(180.))
                        .overflow_y_scroll()
                        .p_3()
                        .rounded(px(6.))
                        .bg(rgb(RAISED))
                        .border_1()
                        .border_color(rgb(AMBER))
                        .text_size(px(13.))
                        .line_height(px(19.))
                        .when_some(error, |card, error| {
                            card.child(div().font_weight(FontWeight::SEMIBOLD).text_color(rgb(AMBER)).child("Session error"))
                                .child(div().mt_1().text_color(rgb(TEXT)).child(error))
                        })
                        .when_some(recovery, |card, summary| {
                            card.child(
                                div()
                                    .debug_selector(|| "conversation-recovery".into())
                                    .flex()
                                    .items_start()
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .child(div().text_color(rgb(AMBER)).child(summary))
                                            .child(div().text_color(rgb(MUTED)).child("Nothing was replayed automatically. Check what already happened before retrying.")),
                                    )
                                    .child(
                                        div()
                                            .debug_selector(|| "dismiss-recovery".into())
                                            .flex_shrink_0()
                                            .child(
                                                control("Dismiss interrupted turn notice", IconName::Close, false)
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        if let Some(session) = this.vm.session {
                                                            cx.emit(DismissRecovery(session));
                                                        }
                                                    })),
                                            ),
                                    ),
                            )
                        }),
                )
            })
    }
}

fn copy_button(label: &'static str, text: SharedString) -> impl IntoElement {
    control(label, IconName::Copy, false).on_click(move |_, _, cx| {
        cx.write_to_clipboard(ClipboardItem::new_string(text.to_string()))
    })
}

/// Continue in a copy of the conversation that ends at the record `through`.
pub struct Fork {
    pub session: i64,
    pub through: RecordSeq,
}
impl gpui::EventEmitter<Fork> for Conversation {}

pub struct OpenSubagent(pub String);
impl EventEmitter<OpenSubagent> for Conversation {}

/// The operator closed the saved-session notice; the payload is the session number.
pub struct DismissRecovery(pub i64);
impl EventEmitter<DismissRecovery> for Conversation {}

impl Conversation {
    #[expect(clippy::too_many_arguments, reason = "one element with all its parts")]
    fn message(
        &self,
        key: RecordSeq,
        role: Role,
        source: String,
        previews: Option<Div>,
        fork: Option<RecordSeq>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let index = key.0 as usize;
        let source = SharedString::from(source);
        let (name, glyph) = model::author(role);
        let user = matches!(role, Role::User);
        let accent = match role {
            Role::User => MUTED,
            Role::Agent => ACCENT,
            Role::Question | Role::Interrupted => AMBER,
        };
        let has_text = !source.is_empty();
        let body = markdown::render(index, &source, window, cx);
        let actions = div()
            .flex()
            .items_center()
            .gap_1()
            .opacity(0.)
            .group_hover("chat-message", |s| s.opacity(1.))
            .when_some(fork, |row, through| {
                row.child(
                    div()
                        .id("fork")
                        .debug_selector(move || format!("fork-{index}"))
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
                                cx.emit(Fork { session, through });
                            }
                        })),
                )
            })
            .when(has_text, |s| s.child(copy_button("Copy message", source)));
        let header = row(22.)
            .text_size(px(13.))
            .font_weight(FontWeight::SEMIBOLD)
            .child(div().flex().text_color(rgb(accent)).child(icon(glyph)))
            .child(div().text_color(rgb(accent)).child(name))
            .child(div().flex_1())
            .child(actions);
        // Keep Markdown paint local to the message even while the list reflows.
        let content = div()
            .min_w_0()
            .overflow_hidden()
            .when(user, |s| {
                s.bg(rgba(0xffffff10))
                    .rounded(px(14.))
                    .rounded_tr(px(5.))
                    .px(px(15.))
                    .py(px(10.))
            })
            .when(has_text, |s| s.child(body))
            .children(previews);
        div()
            .id(("message", index))
            .group("chat-message")
            .w_full()
            .min_w_0()
            .flex_shrink_0()
            .flex()
            .flex_col()
            .pt(px(if user { 22. } else { 16. }))
            .pb(px(12.))
            .when(user, |s| s.items_end())
            .child(
                div()
                    .min_w_0()
                    .debug_selector(|| format!("chat-block-{index}"))
                    .when(user, |s| s.max_w(relative(0.86)).min_w(px(128.)))
                    .when(!user, |s| s.w_full())
                    .child(header.mb(px(5.)))
                    .child(content),
            )
            .into_any_element()
    }
}
