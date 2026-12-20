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

fn synthetic_messages(count: usize) -> Vec<DialogueMessage> {
    (0..count)
        .map(|i| match i % 4 {
            0 => DialogueMessage::User(format!("Message {i}: review the task.")),
            1 => DialogueMessage::Agent(format!("## Result {i}\n\n- **First** check passed.\n- `Second` check passed.\n\nNo more changes.")),
            2 => DialogueMessage::Agent(format!("Example {i}:\n\n```rust\nlet count = {i};\n```")),
            _ => DialogueMessage::Agent(format!("Message {i}\n\n{}", "This paragraph wraps when the pane changes width. ".repeat(10))),
        })
        .collect()
}

pub fn open(cx: &mut App, rows: Option<usize>) {
    let options = WindowOptions {
        titlebar: Some(TitlebarOptions {
            title: Some("Agentor · Component Gallery".into()),
            ..Default::default()
        }),
        ..Default::default()
    };
    if let Err(e) = cx.open_window(options, |w, cx| {
        let view = cx.new(|cx| Gallery::new(w, cx, rows));
        cx.new(|cx| Root::new(view, w, cx))
    }) {
        eprintln!("Gallery: {e}");
        cx.quit();
    }
}
struct Gallery {
    execution: Entity<crate::execution::Execution>,
    settings: Entity<crate::settings::Settings>,
    first_launch: Entity<crate::diagnostic_choice::Choice>,
    sessions: Entity<Sessions>,
    conversation: Entity<Conversation>,
    saved_preview: Entity<crate::saved_history::SavedHistory>,
    editor: Entity<Composer>,
    running: Entity<Composer>,
    feedback: String,
    inspector: Entity<Inspector>,
}
impl Gallery {
    fn new(w: &mut Window, cx: &mut Context<Self>, rows: Option<usize>) -> Self {
        let sessions = cx.new(|cx| {
            Sessions::new(
                sessions::Props {
                    directory: "Example".into(),
                    groups: vec![
                        agentor_desktop_model::sessions::Group {
                            directory: "Example".into(),
                            label: "Example".into(),
                            entries: vec![],
                        },
                        agentor_desktop_model::sessions::Group {
                            directory: "Website".into(),
                            label: "Website".into(),
                            entries: vec![Entry {
                                number: 1,
                                title: "Check accessibility".into(),
                                busy: true,
                                waiting: false,
                            }],
                        },
                        agentor_desktop_model::sessions::Group {
                            directory: "Offline".into(),
                            label: "Offline · unavailable".into(),
                            entries: vec![],
                        },
                    ],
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
            this.feedback = match event {
                sessions::Event::Delete(_, n) => {
                    format!("Preview: confirmed deletion of #{n} (no data removed)")
                }
                sessions::Event::RemoveFolder(path) => {
                    format!(
                        "Preview: confirmed removal of {} (no data removed)",
                        path.display()
                    )
                }
                _ => format!("Preview: {event:?}"),
            };
            cx.notify();
        })
        .detach();
        let conversation = cx.new(|cx| {
            let mut view = Conversation::default();
            view.activity(crate::activity::example());
            view.sync(
                Some(1),
                Some(SessionSnapshot {
                    instance_id: SessionInstanceId(1),
                    session_id: None,
                    agent_id: None,
                    tasks: agentor_desktop_model::tasks::example().tasks,
                    active_command: None,
                    queued_commands: vec![],
                    revision: 1,
                    phase: SessionPhase::Idle,
                    messages: rows.map_or_else(|| (0..100).map(|_| DialogueMessage::Agent("Before\n\n- **Tasks** — новые задачи сверху.\n- **Agents** — список и статусы обновляются автоматически каждые 500 мс.\n- **Context** — закреплён сверху и остаётся видимым при прокрутке задач.\n\nAfter".into())).chain(vec![
                        DialogueMessage::User("Show a sample.".into()),
                        DialogueMessage::Agent(
                            "Готово. На Windows **Agentor Desktop запускается без терминального окна**, как обычное графическое приложение.\n\n- В EXE встроена иконка синего робота в 10 разрешениях от 16×16 до 256×256.\n- Иконка отображается в Проводнике и ярлыках.\n- CLI продолжает работать в терминале без изменений.\n\nПроверил прямой запуск приложения и извлечение иконки из EXE средствами Windows. Все 20 тестов Desktop, сборка и lint прошли.\n\n**Запускать двойным кликом:**\n`C:\\Dev\\agentor\\target\\debug\\agentor-desktop.exe`".into(),
                        ),
                    ]).chain((0..4).map(|_| DialogueMessage::User("Next".into()))).collect(), synthetic_messages).into(),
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
                mode: "ReadWrite".into(),
                model: busy.then(|| "example/long-context-instruct-preview".into()),
                profile: busy.then(|| "Workspace security reviewer".into()),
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
            saved_preview: cx.new(|_| crate::saved_history::SavedHistory::example()),
            execution: cx.new(crate::execution::Execution::example),
            settings: cx.new(crate::settings::Settings::example),
            first_launch: cx.new(|_| crate::diagnostic_choice::Choice::new(None, Ok(None))),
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
                div()
                    .flex()
                    .flex_col()
                    .h(px(480.))
                    .w(px(660.))
                    .max_w_full()
                    .child(self.conversation.clone()),
            )
            .child(heading().child("Saved session · read-only preview"))
            .child(div().h(px(280.)).child(self.saved_preview.clone()))
            .child(heading().child("First launch · local diagnostics"))
            .child(div().h(px(240.)).child(self.first_launch.clone()))
            .child(div().h(px(480.)).child(self.settings.clone()))
            .child(div().h(px(540.)).child(self.execution.clone()))
            .children({
                use agentor_desktop_model::notifications::{Banner, Outcome::*};
                [Finished, Question, Failed]
                    .into_iter()
                    .enumerate()
                    .map(|(i, outcome)| {
                        crate::notification::bar(
                            Banner {
                                number: i as i64 + 1,
                                outcome,
                                remaining: 2 - i,
                            },
                            |_, _, _| {},
                        )
                    })
            })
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
                            .child(Sessions::tabs(&self.sessions, cx)),
                    ),
            )
            .child(heading().child("Composer · editable / running"))
            .child(self.editor.clone())
            .child(
                div()
                    .w(px(crate::layout::MIN_CHAT))
                    .child(self.running.clone()),
            )
            .child(heading().child("Context · before first request"))
            .child(crate::context::render(
                &agentor_desktop_model::context::Props::Pending {
                    window: Some(128000),
                },
            ))
            .children(self.inspector.read(cx).decisions())
            .child(
                div()
                    .flex()
                    .flex_col()
                    .h(px(440.))
                    .child(self.inspector.clone()),
            )
    }
}
