//! Offline component gallery. No project, settings, runtime or real approvals.
use crate::{
    composer::{self, Composer},
    contracts::Entry,
    conversation::Conversation,
    inspector::Inspector,
    sessions::{self, Sessions},
    theme::*,
    ui::{control, send},
};
use agentor_protocol::{DialogueMessage, SessionInstanceId, SessionPhase, SessionSnapshot};
use gpui::{prelude::*, *};
use gpui_component::{IconName, Root};

pub fn open(cx: &mut App) {
    let options = WindowOptions {
        titlebar: Some(TitlebarOptions {
            title: Some("Agentor · Component Gallery".into()),
            ..Default::default()
        }),
        ..Default::default()
    };
    if let Err(e) = cx.open_window(options, |w, cx| {
        let view = cx.new(|cx| Gallery::new(w, cx));
        cx.new(|cx| Root::new(view, w, cx))
    }) {
        eprintln!("Gallery: {e}");
        cx.quit();
    }
}
struct Gallery {
    sessions: Entity<Sessions>,
    conversation: Entity<Conversation>,
    editor: Entity<Composer>,
    running: Entity<Composer>,
    feedback: String,
    inspector: Entity<Inspector>,
}
impl Gallery {
    fn new(w: &mut Window, cx: &mut Context<Self>) -> Self {
        let sessions = cx.new(|cx| {
            Sessions::new(
                sessions::Props {
                    directory: "Example".into(),
                    current: Some(1),
                    tabs: vec![1, 2],
                    entries: ["Selected", "Running", "Waiting"]
                        .into_iter()
                        .enumerate()
                        .map(|(index, title)| Entry {
                            number: index as i64 + 1,
                            title: title.into(),
                            busy: index == 1,
                            waiting: index == 2,
                        })
                        .collect(),
                    ..Default::default()
                },
                w,
                cx,
            )
        });
        cx.subscribe(&sessions, |this, _, event: &sessions::Event, cx| {
            this.feedback = format!("Preview: {event:?}");
            cx.notify();
        })
        .detach();
        let conversation = cx.new(|cx| {
            let mut view = Conversation::default();
            view.sync(
                Some(1),
                Some(SessionSnapshot {
                    instance_id: SessionInstanceId(1),
                    session_id: None,
                    agent_id: None,
                    tasks: vec![],
                    active_command: None,
                    queued_commands: vec![],
                    revision: 1,
                    phase: SessionPhase::Idle,
                    messages: vec![
                        DialogueMessage::User("Show a sample.".into()),
                        DialogueMessage::Agent(
                            "**Markdown** with code:\n\n```rust\nlet value = 42;\n```".into(),
                        ),
                    ],
                    partial_answer: String::new(),
                    active_tool: None,
                }),
                false,
                cx,
            );
            view
        });
        let mut editor = |busy| {
            let props = composer::Props {
                current: Some(1),
                sessions: vec![1],
                enabled: true,
                busy,
                mode: "ReadOnly".into(),
                models: vec!["Preview".into()],
                profiles: vec!["Reviewer".into()],
                ..Default::default()
            };
            let view = cx.new(|cx| Composer::new(props.clone(), w, cx));
            cx.subscribe_in(
                &view,
                w,
                move |this, editor, event: &composer::Event, w, cx| {
                    this.feedback = match event {
                        composer::Event::Send(_, _) => "Send preview — nothing sent",
                        composer::Event::Stop => "Stop preview",
                        _ => "Selection preview",
                    }
                    .into();
                    editor.update(cx, |editor, cx| editor.sync(props.clone(), w, cx));
                    cx.notify();
                },
            )
            .detach();
            view
        };
        Self {
            sessions,
            conversation,
            editor: editor(false),
            running: editor(true),
            inspector: cx.new(|cx| Inspector::example(w, cx)),
            feedback: "Offline · no project connected".into(),
        }
    }
}
impl Render for Gallery {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .id("gallery")
            .size_full()
            .overflow_y_scroll()
            .bg(rgb(CANVAS))
            .text_color(rgb(TEXT))
            .font_family("IBM Plex Sans")
            .text_size(px(13.))
            .p_4()
            .child(heading().child("Agentor · Component Gallery"))
            .child(
                row(HEADER)
                    .child(control("Default", IconName::Plus, false))
                    .child(control("Selected", IconName::Folder, true))
                    .child(send(false, false))
                    .child(send(true, true))
                    .child(self.feedback.clone()),
            )
            .child(
                div()
                    .flex()
                    .h(px(320.))
                    .child(
                        div()
                            .bg(rgb(PANEL))
                            .w(px(SIDE))
                            .child(self.sessions.clone()),
                    )
                    .child(
                        div()
                            .min_w_0()
                            .flex_1()
                            .flex()
                            .flex_col()
                            .child(Sessions::tabs(&self.sessions, cx))
                            .child(Sessions::toolbar(&self.sessions, cx))
                            .children(Sessions::editor(&self.sessions, cx))
                            .child(self.conversation.clone()),
                    ),
            )
            .child(heading().child("Composer · editable / running"))
            .child(self.editor.clone())
            .child(self.running.clone())
            .child(div().h(px(440.)).child(self.inspector.clone()))
    }
}
