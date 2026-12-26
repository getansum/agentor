//! Independent worker dialogue, using the same components as a main session.
use crate::{
    composer::{self, Composer},
    conversation::{Conversation, QueueAction},
    inspector::{self, Inspector},
    session::AgentChatState,
    theme::*,
};
use agentor_desktop_model::activity::QueueId;
use agentor_protocol::{
    AnswerQuestion, PermissionRequestId, PermissionResponse, SessionInstanceId, SessionPhase,
    SessionView,
};
use gpui::{prelude::*, *};
use gpui_component::{Disableable, button::Button};

#[derive(Clone, Debug, Hash, PartialEq, Eq)]
pub struct Key {
    pub owner: i64,
    pub id: String,
}

#[derive(Clone)]
pub enum Command {
    Send(String, Vec<crate::contracts::Attachment>),
    Answer(AnswerQuestion),
    Resolve(PermissionRequestId, PermissionResponse),
    Resume,
    Stop,
    CancelTask(agentor_protocol::TaskIdentity),
    Queue(QueueId, Option<String>),
}

pub enum Event {
    Watch,
    Run(SessionInstanceId, Command),
}
impl EventEmitter<Event> for Chat {}

// Each Chat has its own Composer and Conversation, so its numeric presentation
// slot is local. Only the protocol instance ID is sent to the backend.
const SLOT: i64 = 0;

pub struct Chat {
    conversation: Entity<Conversation>,
    composer: Entity<Composer>,
    inspector: Entity<Inspector>,
    state: AgentChatState,
    pending: bool,
    ack: u64,
    error: Option<String>,
}

impl Chat {
    pub fn new(w: &mut Window, cx: &mut Context<Self>) -> Self {
        let conversation = cx.new(|_| Conversation::default());
        let composer = cx.new(|cx| Composer::new(Self::composer_props(), w, cx));
        let inspector = cx.new(|cx| Inspector::new(w, cx));
        cx.subscribe(
            &composer,
            |this, _, event: &composer::Event, cx| match event {
                composer::Event::Send(text, images) => {
                    this.run(Command::Send(text.clone(), images.clone()), cx);
                }
                composer::Event::Stop => this.run(Command::Stop, cx),
                _ => {}
            },
        )
        .detach();
        cx.subscribe(
            &inspector,
            |this, _, event: &inspector::Event, cx| match event {
                // Only the main conversation is offered a model.
                inspector::Event::NextModel(_) | inspector::Event::DefaultModel(_) => {}
                inspector::Event::Answer(answer) => this.run(Command::Answer(answer.clone()), cx),
                inspector::Event::Resolve(event) => {
                    this.run(Command::Resolve(event.id, event.response.clone()), cx);
                }
                inspector::Event::CancelTask(id) => this.run(Command::CancelTask(*id), cx),
                inspector::Event::Agent(_) => {}
            },
        )
        .detach();
        cx.subscribe(&conversation, |this, _, event: &QueueAction, cx| {
            let (id, text) = match event {
                QueueAction::Edit(_, id, text) => (*id, Some(text.clone())),
                QueueAction::Remove(_, id) => (*id, None),
            };
            this.run(Command::Queue(id, text), cx);
        })
        .detach();
        Self {
            conversation,
            composer,
            inspector,
            state: AgentChatState::default(),
            pending: false,
            ack: 0,
            error: None,
        }
    }

    fn composer_props() -> composer::Props {
        composer::Props {
            current: Some(SLOT),
            sessions: vec![SLOT],
            fixed_configuration: true,
            ..Default::default()
        }
    }

    pub fn set_media_root(&mut self, root: Option<std::path::PathBuf>, cx: &mut Context<Self>) {
        self.conversation
            .update(cx, |view, _| view.media_root = root);
    }

    pub fn sync(
        &mut self,
        state: Option<&AgentChatState>,
        pending: bool,
        w: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let mut next = state.cloned().unwrap_or_default();
        if next.view.is_none() {
            next.view.clone_from(&self.state.view);
            next.activity = self.state.activity.clone();
            next.activity.queued.clear();
            next.coding = self.state.coding;
            next.archived = self.state.archived;
        }
        next.loading |= state.is_none() && pending && self.error.is_none();
        self.conversation.update(cx, |view, cx| {
            view.set_worker_controls(next.available && !next.coding && !next.archived && !pending);
            view.activity(next.activity.clone());
            view.live_tools.clone_from(&next.live_tools);
            view.sync(Some(SLOT), next.view.clone(), false, cx);
        });
        self.inspector.update(cx, |view, cx| {
            view.sync(
                inspector::Props::new(
                    next.view
                        .as_ref()
                        .filter(|_| next.available)
                        .map(|view| &view.state.phase),
                    next.requests.clone(),
                    Default::default(),
                    next.context.clone(),
                    None,
                    next.tasks.clone(),
                ),
                cx,
            );
            view.set_pending(pending || !next.available || next.archived, cx);
        });
        self.state = next;
        self.pending = pending;
        self.sync_composer(w, cx);
        cx.notify();
    }

    pub fn inspector(&self) -> Entity<Inspector> {
        self.inspector.clone()
    }

    pub fn ack(&mut self, error: Option<String>, w: &mut Window, cx: &mut Context<Self>) {
        self.error = error;
        self.ack = self.ack.wrapping_add(1);
        self.sync_composer(w, cx);
        cx.notify();
    }

    fn sync_composer(&self, w: &mut Window, cx: &mut Context<Self>) {
        self.composer.update(cx, |view, cx| {
            view.sync(
                composer::Props {
                    enabled: self.state.available
                        && !self.pending
                        && (self.busy() || self.can_send()),
                    busy: self.busy(),
                    send_blocked: !self.can_send(),
                    attachments_blocked: self.state.coding,
                    ack: self.ack,
                    error: self.error.is_some(),
                    ..Self::composer_props()
                },
                w,
                cx,
            );
        });
    }

    pub(crate) fn busy(&self) -> bool {
        self.state.available
            && self.state.view.as_ref().is_some_and(|view| {
                view.state.phase == SessionPhase::Running || view.state.active_command.is_some()
            })
    }

    fn can_send(&self) -> bool {
        self.state.available
            && !self.state.coding
            && self.state.view.as_ref().is_some_and(|view| {
                matches!(view.state.phase, SessionPhase::Idle | SessionPhase::Running)
            })
    }

    fn can_resume(&self) -> bool {
        self.state.available
            && !self.busy()
            && self
                .state
                .view
                .as_ref()
                .is_some_and(|view| matches!(view.state.phase, SessionPhase::AnswerRecorded(_)))
    }

    fn run(&self, command: Command, cx: &mut Context<Self>) {
        if self.pending || !self.state.available || self.state.archived {
            return;
        }
        let Some(SessionView { state, .. }) = &self.state.view else {
            return;
        };
        let allowed = match &command {
            Command::Send(..) => self.can_send(),
            Command::Stop => self.busy(),
            Command::CancelTask(id) => state.tasks.iter().any(|task| task.id == *id),
            Command::Resume => self.can_resume(),
            Command::Queue(id, _) => {
                !self.state.coding && self.state.activity.queued.iter().any(|q| q.id == *id)
            }
            Command::Answer(answer) => {
                matches!(&state.phase, SessionPhase::WaitingForAnswer(q) if q.id == answer.question_id)
            }
            Command::Resolve(id, _) => self.state.requests.iter().any(|request| request.id == *id),
        };
        if allowed {
            cx.emit(Event::Run(state.instance_id, command));
        }
    }

    pub fn needs_attention(&self) -> bool {
        self.state.available
            && (!self.state.requests.is_empty()
                || self.state.view.as_ref().is_some_and(|view| {
                    matches!(view.state.phase, SessionPhase::WaitingForAnswer(_))
                }))
    }

    pub fn status(&self) -> &'static str {
        if self.state.loading {
            return "Loading…";
        }
        if !self.state.available {
            return "Unavailable";
        }
        match self.state.view.as_ref().map(|view| &view.state.phase) {
            Some(SessionPhase::WaitingForAnswer(_)) => "Waiting for answer",
            Some(SessionPhase::AnswerRecorded(_)) => "Answer recorded",
            Some(SessionPhase::Failed) => "Failed",
            _ if !self.state.requests.is_empty() => "Waiting for approval",
            _ if self.busy() => "Running",
            _ => "Idle",
        }
    }

    pub fn status_color(&self) -> u32 {
        match self.status() {
            "Running" => ACCENT,
            "Waiting for answer" | "Waiting for approval" | "Failed" => AMBER,
            _ => MUTED,
        }
    }

    #[cfg(test)]
    pub fn focus(&self, w: &mut Window, cx: &mut Context<Self>) {
        self.composer
            .update(cx, |composer, cx| composer.focus(w, cx));
    }
}

impl Render for Chat {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let resume = self.can_resume();
        let error = self.error.as_ref().or(self.state.error.as_ref()).cloned();
        div()
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .w_full()
            .min_w_0()
            .max_w(px(COLUMN + 32.))
            .when_some(error, |s, error| {
                s.child(
                    div()
                        .id("worker-error")
                        .max_h(px(72.))
                        .overflow_y_scroll()
                        .px_4()
                        .py_2()
                        .text_color(rgb(AMBER))
                        .child(error),
                )
            })
            .child(self.conversation.clone())
            .children(self.inspector.read(cx).decisions())
            .when(!self.state.available && !self.state.loading, |s| {
                s.child(
                    row(34.).px_4().child(
                        Button::new("retry-agent")
                            .label("Reconnect")
                            .disabled(self.pending)
                            .on_click(cx.listener(|this, _, _, cx| {
                                if !this.pending {
                                    cx.emit(Event::Watch);
                                }
                            })),
                    ),
                )
            })
            .when(resume, |s| {
                s.child(
                    row(34.).px_4().child(
                        Button::new("resume-agent")
                            .label("Resume")
                            .disabled(self.pending)
                            .on_click(cx.listener(|this, _, _, cx| this.run(Command::Resume, cx))),
                    ),
                )
            })
            .when(self.state.coding || self.state.archived, |s| {
                s.child(
                    div()
                        .px_4()
                        .py_1()
                        .text_color(rgb(MUTED))
                        .child(if self.state.archived {
                            "Saved agent history · read only"
                        } else {
                            "Coding worker · assign new work through the parent session"
                        }),
                )
            })
            .when(!self.state.archived, |s| s.child(self.composer.clone()))
    }
}
