//! Inline review of the history cut. The coordinator owns branch creation and delivery.
use super::*;
use agentor_protocol::{ImageRef, SessionInstanceId};
use gpui_component::{
    Disableable, Sizable,
    button::{Button, ButtonVariants},
    input::{Input, InputEvent, InputState},
};

/// Create a new branch at the opening record of a saved message.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Rewind {
    pub session: i64,
    pub anchor: RecordSeq,
    pub kind: RewindKind,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RewindKind {
    Before,
    Through,
    Edit { text: String, images: Vec<ImageRef> },
    EditReply { text: String },
}
impl EventEmitter<Rewind> for Conversation {}

pub struct OpenRewindSource(pub i64);
impl EventEmitter<OpenRewindSource> for Conversation {}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Target {
    session: i64,
    instance: SessionInstanceId,
    anchor: RecordSeq,
}

pub(super) struct Draft {
    target: Target,
    stage: Stage,
}

enum Stage {
    Before,
    Through,
    Edit {
        input: Entity<InputState>,
        // None denotes an assistant reply, which is saved, not sent.
        images: Option<Vec<ImageRef>>,
        _input_events: Subscription,
    },
}

#[derive(Clone, Copy)]
enum Choice {
    Before,
    Through,
    Edit,
}

impl Conversation {
    /// Update the source link alongside the matching transcript snapshot.
    pub fn set_rewind_source(&mut self, source: Option<i64>) {
        self.rewind_source = source;
    }

    /// Unlock after delivery. A failure leaves the draft in the same transcript.
    pub fn rewind_finished(&mut self, success: bool, cx: &mut Context<Self>) {
        if self.rewind_pending {
            self.rewind_pending = false;
            if success {
                self.rewind = None;
            }
            cx.notify();
        }
    }

    fn rewind_target(&self, anchor: RecordSeq) -> Option<Target> {
        if self.worker_controls.is_some() {
            return None;
        }
        Some(Target {
            session: self.vm.session?,
            instance: self.history.as_ref()?.state.instance_id,
            anchor,
        })
    }

    fn rewind_item(&self, target: Target) -> Option<&TranscriptItem> {
        if self.rewind_target(target.anchor)? != target {
            return None;
        }
        let entries = self.history.as_ref()?.transcript.entries();
        let index = entries
            .binary_search_by_key(&target.anchor, |entry| entry.seq)
            .ok()?;
        match &entries[index].item {
            item @ (TranscriptItem::User { .. }
            | TranscriptItem::Agent {
                state: TextState::Complete,
                ..
            }) => Some(item),
            _ => None,
        }
    }

    pub(super) fn reply_was_edited(&self, anchor: RecordSeq) -> bool {
        matches!(
            self.rewind_target(anchor)
                .and_then(|target| self.rewind_item(target)),
            Some(TranscriptItem::Agent {
                edited_by_user: true,
                ..
            })
        )
    }

    pub(super) fn reconcile_rewind(&mut self, session: Option<i64>) {
        if let Some(draft) = &self.rewind
            && (Some(draft.target.session) != session || self.rewind_item(draft.target).is_none())
        {
            self.rewind = None;
        }
    }

    pub(super) fn rewind_source_link(&self, cx: &mut Context<Self>) -> Option<impl IntoElement> {
        let source = self.rewind_source.filter(|source| {
            self.worker_controls.is_none()
                && self.vm.session.is_some_and(|session| session != *source)
        })?;
        let session = self.vm.session;
        Some(
            div().px_4().py_1().child(marked(
                "rewind-source",
                button(
                    "rewind-source",
                    format!("Open source conversation #{source}"),
                )
                .on_click(cx.listener(move |this, _, _, cx| {
                    if this.worker_controls.is_none()
                        && this.vm.session == session
                        && this.rewind_source == Some(source)
                    {
                        cx.emit(OpenRewindSource(source));
                    }
                })),
            )),
        )
    }

    pub(super) fn rewind_actions(
        &self,
        anchor: RecordSeq,
        user: bool,
        cx: &mut Context<Self>,
    ) -> Option<impl IntoElement> {
        let target = self.rewind_target(anchor)?;
        let disabled = self.rewind_pending || self.rewind.is_some() || self.editing.is_some();
        let action = |id: &'static str, button: Button, choice| {
            div()
                .debug_selector(move || format!("rewind-{id}-{}", anchor.0))
                .child(button.disabled(disabled).on_click(cx.listener(
                    move |this, _, window, cx| {
                        this.choose_rewind(target, choice, window, cx);
                    },
                )))
        };
        Some(
            div()
                .flex()
                .items_center()
                .child(action(
                    "edit",
                    crate::assets::edit_button(if user {
                        "Edit and continue"
                    } else {
                        "Edit reply"
                    }),
                    Choice::Edit,
                ))
                .child(action(
                    "before",
                    control(
                        if user {
                            "Undo this message"
                        } else {
                            "Rewind before this reply"
                        },
                        IconName::Undo2,
                        false,
                    ),
                    Choice::Before,
                ))
                .child(action(
                    "through",
                    control("Continue from here", IconName::ArrowRight, false),
                    Choice::Through,
                )),
        )
    }

    fn choose_rewind(
        &mut self,
        target: Target,
        choice: Choice,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.rewind_pending || self.rewind.is_some() || self.editing.is_some() {
            return;
        }
        let Some(item) = self.rewind_item(target) else {
            return;
        };
        let stage = match choice {
            Choice::Before => Stage::Before,
            Choice::Through => Stage::Through,
            Choice::Edit => {
                let (text, images) = match item {
                    TranscriptItem::User { text, images } => (text, Some(images.clone())),
                    TranscriptItem::Agent { text, .. } => (text, None),
                    _ => return,
                };
                let input = cx.new(|cx| InputState::new(window, cx).auto_grow(2, 8));
                input.update(cx, |input, cx| {
                    input.set_value(text.clone(), window, cx);
                    input.focus(window, cx);
                });
                let events = cx.subscribe(&input, |_, _, event: &InputEvent, cx| {
                    if matches!(event, InputEvent::Change) {
                        cx.notify();
                    }
                });
                Stage::Edit {
                    input,
                    images,
                    _input_events: events,
                }
            }
        };
        self.rewind = Some(Draft { target, stage });
        cx.notify();
    }

    fn confirm_rewind(&mut self, target: Target, cx: &mut Context<Self>) {
        if self.rewind_pending || self.rewind_item(target).is_none() {
            return;
        }
        let Some(draft) = self.rewind.as_ref().filter(|draft| draft.target == target) else {
            return;
        };
        let kind = match &draft.stage {
            Stage::Before => RewindKind::Before,
            Stage::Through => RewindKind::Through,
            Stage::Edit { input, images, .. } => {
                let text = input.read(cx).value().to_string();
                if text.trim().is_empty() && images.as_ref().is_none_or(Vec::is_empty) {
                    return;
                }
                match images {
                    Some(images) => RewindKind::Edit {
                        text,
                        images: images.clone(),
                    },
                    None => RewindKind::EditReply { text },
                }
            }
        };
        self.rewind_pending = true;
        cx.emit(Rewind {
            session: target.session,
            anchor: target.anchor,
            kind,
        });
        cx.notify();
    }

    pub(super) fn rewind_is_editing(&self, anchor: RecordSeq) -> bool {
        matches!(&self.rewind, Some(Draft { target, stage: Stage::Edit { .. } }) if target.anchor == anchor)
    }

    pub(super) fn rewind_panel(&self, anchor: RecordSeq, cx: &mut Context<Self>) -> Option<Div> {
        let draft = self
            .rewind
            .as_ref()
            .filter(|draft| draft.target.anchor == anchor)?;
        let target = draft.target;
        self.rewind_item(target)?;
        let cancel = control("Cancel rewind", IconName::Close, false)
            .disabled(self.rewind_pending)
            .on_click(cx.listener(move |this, _, _, cx| {
                if !this.rewind_pending
                    && this
                        .rewind
                        .as_ref()
                        .is_some_and(|draft| draft.target == target)
                {
                    this.rewind = None;
                    cx.notify();
                }
            }));
        let mut panel = div()
            .mt_2()
            .p_2()
            .min_w_0()
            .rounded(px(6.))
            .border_1()
            .border_color(rgb(EDGE))
            .bg(rgb(RAISED))
            .flex()
            .flex_col()
            .gap_2()
            .text_size(px(13.))
            .line_height(px(19.));
        let controls = div().flex().flex_wrap().gap_1();
        let (detail, submit, invalid) = match &draft.stage {
            Stage::Before => (
                "The new branch will leave out this message and everything after it. No model will run.",
                "Create branch before this message",
                false,
            ),
            Stage::Through => (
                "The new branch will keep this message and leave out everything after it. No model will run.",
                "Create branch here",
                false,
            ),
            Stage::Edit { input, images, .. } => {
                panel = panel.child(Input::new(input).w_full().disabled(self.rewind_pending));
                if let Some(images) = images.as_ref().filter(|images| !images.is_empty()) {
                    let label = if images.len() == 1 {
                        "1 image stays attached".into()
                    } else {
                        format!("{} images stay attached", images.len())
                    };
                    panel = panel.child(div().text_color(rgb(MUTED)).child(label));
                }
                let blank = input.read(cx).value().trim().is_empty();
                match images {
                    Some(images) => (
                        "The edited message will be sent in a new branch, without any later messages.",
                        "Send in new branch",
                        blank && images.is_empty(),
                    ),
                    None => (
                        "The new branch will mark this reply as edited by you and leave out later messages. No model will run.",
                        "Save edited reply in new branch",
                        blank,
                    ),
                }
            }
        };
        Some(panel
            .child(div().child(detail))
            .child(div().text_color(rgb(AMBER)).debug_selector(|| "rewind-warning".into())
                .child("The source conversation stays available. Files and work in the source are not rolled back or stopped."))
            .child(controls.child(marked("rewind-cancel", cancel)).child(marked("rewind-confirm",
                control(if self.rewind_pending { "Creating branch…" } else { submit }, IconName::Check, false)
                    .primary()
                    .disabled(self.rewind_pending || invalid)
                    .on_click(cx.listener(move |this, _, _, cx| this.confirm_rewind(target, cx))),
            ))))
    }
}

fn marked(id: &'static str, button: Button) -> Div {
    div().debug_selector(move || id.into()).child(button)
}

fn button(id: &'static str, label: impl Into<SharedString>) -> Button {
    Button::new(id).small().ghost().label(label)
}
