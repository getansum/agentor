use crate::session::{self, Action, State};
use agentor_protocol::{DialogueMessage, SessionPhase};
use gpui::{prelude::*, *};
use gpui_component::input::{Input, InputEvent, InputState};
use std::path::PathBuf;
use tokio::sync::{mpsc, watch};

const PANEL: u32 = 0x181818;
const EDGE: u32 = 0x2b2b2b;
const MUTED: u32 = 0xaaaaaa;

pub struct Workspace {
    project: String,
    directory: String,
    input: Entity<InputState>,
    actions: mpsc::Sender<Action>,
    state: watch::Receiver<State>,
    pending: bool,
    scroll: ScrollHandle,
}

impl Workspace {
    pub fn new(directory: PathBuf, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let project = directory
            .file_name()
            .unwrap_or(directory.as_os_str())
            .to_string_lossy()
            .into_owned();
        let path = directory.display().to_string();
        let (actions, state) = session::connect(directory);
        let mut updates = state.clone();
        cx.spawn(async move |view, cx| {
            while updates.changed().await.is_ok() {
                if view
                    .update(cx, |view, cx| {
                        view.pending = false;
                        view.scroll.scroll_to_bottom();
                        cx.notify();
                    })
                    .is_err()
                {
                    break;
                }
            }
        })
        .detach();
        let input = cx.new(|cx| InputState::new(window, cx).placeholder("Message Agentor…"));
        cx.subscribe_in(&input, window, |this, _, event, window, cx| {
            if matches!(event, InputEvent::PressEnter { .. }) && !this.busy() {
                this.submit(window, cx);
            }
        })
        .detach();
        Self {
            project,
            directory: path,
            input,
            actions,
            state,
            pending: false,
            scroll: ScrollHandle::new(),
        }
    }

    fn busy(&self) -> bool {
        self.pending || self.state.borrow().busy
    }

    fn submit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.busy() {
            let _ = self.actions.try_send(Action::Stop);
            return;
        }
        let text = self.input.read(cx).value();
        if text.trim().is_empty() || self.state.borrow().snapshot.is_none() {
            return;
        }
        if self
            .actions
            .try_send(Action::Send(text.to_string()))
            .is_ok()
        {
            self.pending = true;
            self.input
                .update(cx, |input, cx| input.set_value("", window, cx));
            cx.notify();
        }
    }

    fn navigator(&self) -> impl IntoElement {
        div()
            .flex()
            .flex_col()
            .w(px(244.))
            .bg(rgb(PANEL))
            .border_r_1()
            .border_color(rgb(EDGE))
            .p_3()
            .gap_3()
            .child(div().truncate().child(self.project.clone()))
            .child(div().text_color(rgb(MUTED)).child("Sessions"))
            .child(
                div()
                    .rounded_sm()
                    .px_2()
                    .py_1()
                    .bg(rgb(0x04395e))
                    .child("Desktop session"),
            )
            .child(div().flex_1())
            .child(
                div()
                    .truncate()
                    .text_size(px(11.))
                    .text_color(rgb(MUTED))
                    .child(self.directory.clone()),
            )
    }

    fn transcript(&self, state: &State) -> impl IntoElement {
        let mut list = div()
            .id("conversation")
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .track_scroll(&self.scroll)
            .px_4();
        if let Some(snapshot) = &state.snapshot {
            for message in &snapshot.messages {
                list = list.child(match message {
                    DialogueMessage::User(text) => message_row("You", text),
                    DialogueMessage::Agent(text) => message_row("Agentor", text),
                });
            }
            if !snapshot.partial_answer.is_empty() {
                list = list.child(message_row("Agentor", &snapshot.partial_answer));
            }
            if let SessionPhase::WaitingForAnswer(question) = &snapshot.phase {
                list = list.child(message_row("Question", &question.text));
                for option in &question.options {
                    list = list.child(option.label.clone());
                }
            }
        }
        if let Some(error) = &state.error {
            list = list.child(div().p_3().text_color(rgb(0xff9999)).child(error.clone()));
        }
        list
    }
}

fn message_row(name: &'static str, text: &str) -> impl IntoElement {
    div()
        .py_3()
        .border_b_1()
        .border_color(rgb(EDGE))
        .child(div().mb_2().text_color(rgb(0x89caff)).child(name))
        .child(text.to_owned())
}

impl Render for Workspace {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let busy = self.busy();
        let state = self.state.borrow();
        let status = if state.error.is_some() {
            "Error"
        } else if state.snapshot.is_none() {
            "Opening project…"
        } else if busy {
            "Running…"
        } else {
            "Ready"
        };
        let tool = state
            .snapshot
            .as_ref()
            .and_then(|s| s.active_tool.as_ref())
            .map(|t| t.name.clone());
        let button = div()
            .id("submit")
            .cursor_pointer()
            .rounded_sm()
            .bg(rgb(0x006bb3))
            .px_3()
            .py_1()
            .text_color(rgb(0xffffff))
            .child(if busy { "Stop" } else { "Send" })
            .on_click(cx.listener(|this, _, window, cx| this.submit(window, cx)));
        let composer = div()
            .mx_4()
            .my_3()
            .p_2()
            .rounded_md()
            .bg(rgb(PANEL))
            .border_1()
            .border_color(rgb(EDGE))
            .child(Input::new(&self.input))
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .mt_1()
                    .child("Read-only")
                    .child(button),
            );
        let center = div()
            .flex_1()
            .min_w_0()
            .flex()
            .flex_col()
            .bg(rgb(0x1f1f1f))
            .child(div().bg(rgb(PANEL)).px_3().py_2().child("Desktop session"))
            .child(
                div().flex_1().min_h_0().flex().justify_center().child(
                    div()
                        .w_full()
                        .max_w(px(692.))
                        .flex()
                        .flex_col()
                        .child(self.transcript(&state))
                        .child(composer),
                ),
            );
        let activity = div()
            .w(px(392.))
            .border_l_1()
            .border_color(rgb(EDGE))
            .p_3()
            .child("Activity")
            .child(
                div()
                    .mt_3()
                    .text_color(rgb(MUTED))
                    .child(tool.unwrap_or_else(|| status.to_string())),
            );
        div()
            .size_full()
            .flex()
            .flex_col()
            .text_size(px(14.))
            .text_color(rgb(0xcccccc))
            .bg(rgb(PANEL))
            .child(
                div()
                    .flex()
                    .flex_1()
                    .min_h_0()
                    .child(self.navigator())
                    .child(center)
                    .when(window.bounds().size.width >= px(1160.), |row| {
                        row.child(activity)
                    }),
            )
            .child(
                div()
                    .border_t_1()
                    .border_color(rgb(EDGE))
                    .px_3()
                    .h(px(24.))
                    .text_size(px(12.))
                    .child(status),
            )
    }
}
