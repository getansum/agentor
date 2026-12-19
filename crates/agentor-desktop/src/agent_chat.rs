//! One worker chat: independent transcript and draft, with acknowledged sends.
use crate::{conversation::Conversation, theme::*, ui::control};
use agentor_protocol::{SessionPhase, SessionSnapshot};
use gpui::{prelude::*, *};
use gpui_component::{
    Disableable, IconName,
    input::{Enter, Input, InputState},
};

#[derive(Clone, Debug, Hash, PartialEq, Eq)]
pub struct Key {
    pub owner: i64,
    pub id: String,
}

pub struct Send(pub agentor_protocol::SessionInstanceId, pub String);
impl EventEmitter<Send> for Chat {}

pub struct Chat {
    conversation: Entity<Conversation>,
    draft: Entity<InputState>,
    snapshot: Option<SessionSnapshot>,
    available: bool,
    pending: Option<String>,
}

impl Chat {
    pub fn new(w: &mut Window, cx: &mut Context<Self>) -> Self {
        Self {
            conversation: cx.new(|_| Conversation::default()),
            draft: cx.new(|cx| {
                InputState::new(w, cx)
                    .placeholder("Message to agent")
                    .auto_grow(1, 6)
            }),
            snapshot: None,
            available: false,
            pending: None,
        }
    }

    pub fn sync(&mut self, snapshot: Option<&SessionSnapshot>, cx: &mut Context<Self>) {
        let available = snapshot.is_some();
        if self.available == available && (!available || snapshot == self.snapshot.as_ref()) {
            return;
        }
        self.available = available;
        if let Some(snapshot) = snapshot {
            self.snapshot = Some(snapshot.clone());
            self.conversation.update(cx, |view, cx| {
                view.sync(None, Some(snapshot.clone()), false, cx)
            });
        }
        cx.notify();
    }

    pub fn ack(&mut self, success: bool, w: &mut Window, cx: &mut Context<Self>) {
        if let Some(original) = self.pending.take()
            && success
            && self.draft.read(cx).value().as_ref() == original
        {
            self.draft
                .update(cx, |draft, cx| draft.set_value("", w, cx));
        }
        cx.notify();
    }

    fn enabled(&self) -> bool {
        self.available
            && self.pending.is_none()
            && self.snapshot.as_ref().is_some_and(|s| {
                !matches!(s.phase, SessionPhase::Running | SessionPhase::Failed)
                    && s.active_command.is_none()
            })
    }

    fn send(&mut self, cx: &mut Context<Self>) {
        let original = self.draft.read(cx).value().to_string();
        if self.enabled()
            && !original.trim().is_empty()
            && let Some(snapshot) = &self.snapshot
        {
            self.pending = Some(original.clone());
            cx.emit(Send(snapshot.instance_id, original.trim().into()));
            cx.notify();
        }
    }
}

impl Render for Chat {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .child(div().flex_1().min_h_0().child(self.conversation.clone()))
            .when(!self.available, |s| {
                s.child(
                    div()
                        .px_3()
                        .text_color(rgb(MUTED))
                        .child("Agent is unavailable"),
                )
            })
            .child(
                row(48.)
                    .px_3()
                    .capture_action(cx.listener(|this, _: &Enter, _, cx| {
                        cx.stop_propagation();
                        this.send(cx);
                    }))
                    .child(div().flex_1().child(Input::new(&self.draft)))
                    .child(
                        control("Send to agent", IconName::ArrowUp, false)
                            .disabled(!self.enabled())
                            .on_click(cx.listener(|this, _, _, cx| this.send(cx))),
                    ),
            )
    }
}
