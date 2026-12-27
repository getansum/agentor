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
use agentor_desktop_model::{
    activity::{Activity, QueueId, QueuedMessage},
    fixtures::{self, Conversation as Script},
};
use agentor_protocol::{SessionInstanceId, SessionPhase};
use gpui::{prelude::*, *};
use gpui_component::{IconName, Root};

fn synthetic(count: usize) -> Script {
    (0..count).fold(Script::default(), |script, i| match i % 4 {
        0 => script.user(format!("Message {i}: review the task.")),
        1 => script.reply(format!("## Result {i}\n\n- **First** check passed.\n- `Second` check passed.\n\nNo more changes.")),
        2 => script.reply(format!("Example {i}:\n\n```rust\nlet count = {i};\n```")),
        _ => script.reply(format!("Message {i}\n\n{}", "This paragraph wraps when the pane changes width. ".repeat(10))),
    })
}

/// Messages that wait while a turn runs.
fn queued(ids: impl IntoIterator<Item = QueueId>) -> Activity {
    let texts = [
        "Review the test results",
        "Compare the screenshot with the previous layout",
        "Check dark mode next.",
    ];
    Activity {
        queued: ids
            .into_iter()
            .zip(texts)
            .enumerate()
            .map(|(images, (id, text))| QueuedMessage {
                id,
                text: text.into(),
                images: images % 2,
            })
            .collect(),
        working: true,
        ..Activity::default()
    }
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
    _media: Option<tempfile::TempDir>,
    worker_workspace: Entity<crate::workspace::Workspace>,
    provider_setup: Entity<crate::setup::Wizard>,
    auth_setup: Entity<crate::setup::Wizard>,
    sessions: Entity<Sessions>,
    conversation: Entity<Conversation>,
    editor: Entity<Composer>,
    running: Entity<Composer>,
    feedback: String,
    inspector: Entity<Inspector>,
    offers: Vec<AnyView>,
    default_offers: Vec<AnyView>,
}
/// A card per example; a decision only reports itself.
fn decision_cards<O: crate::decision_card::Decidable>(
    offers: Vec<O>,
    cx: &mut Context<Gallery>,
) -> Vec<AnyView> {
    offers
        .into_iter()
        .map(|offer| {
            let card = cx.new(|cx| {
                let mut card = crate::decision_card::DecisionCard::default();
                card.sync(Some(offer), cx);
                card
            });
            cx.subscribe(
                &card,
                |this, _, decision: &agentor_desktop_model::next_model::Decision, cx| {
                    this.feedback = format!("{:?} preview — nothing changed", decision.choice);
                    cx.notify();
                },
            )
            .detach();
            card.into()
        })
        .collect()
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
        let media = rows.is_none().then(tempfile::tempdir).and_then(Result::ok);
        let media_root = media
            .as_ref()
            .and_then(|dir| dir.path().canonicalize().ok());
        let sample = media_root.as_ref().and_then(|root| {
            let pixels = (0..144)
                .flat_map(|y| {
                    (0..240).flat_map(move |x| {
                        if (x - 120_i32).pow(2) + (y - 72_i32).pow(2) < 38_i32.pow(2) {
                            [249, 194, 110, 255]
                        } else {
                            [32 + x as u8 / 4, 53 + y as u8 / 2, 105, 255]
                        }
                    })
                })
                .collect();
            agentor_runtime::media::MediaStore::new(root)
                .rgba(240, 144, pixels)
                .ok()
        });
        let conversation = cx.new(|cx| {
            let mut view = Conversation::default();
            view.media_root.clone_from(&media_root);
            view.activity(queued([QueueId::Input(0), QueueId::Input(1)]));
            if rows.is_none() {
                view.set_rewind_source(Some(2));
                view.set_error(Some("model provider quota exhausted; check the provider's billing and usage limits".into()));
                view.set_recovery(agentor_desktop_model::conversation::RecoveryNotice {
                    interrupted_turns: 1,
                    unknown_actions: 2,
                });
            }
            let shown = match rows {
                Some(rows) => synthetic(rows).view(SessionPhase::Idle),
                None => {
                    let greeting = (0..100).fold(Script::default(), |script, _| {
                        script.reply("Before\n\n- **Tasks** — новые задачи сверху.\n- **Agents** — список и статусы обновляются автоматически каждые 500 мс.\n- **Context** — закреплён сверху и остаётся видимым при прокрутке задач.\n\nAfter")
                    })
                    .media("Can you describe this image?", sample.into_iter().collect())
                    .reply("Готово. На Windows **Agentor Desktop запускается без терминального окна**, как обычное графическое приложение.\n\n- В EXE встроена иконка синего робота в 10 разрешениях от 16×16 до 256×256.\n- Иконка отображается в Проводнике и ярлыках.\n- CLI продолжает работать в терминале без изменений.\n\nПроверил прямой запуск приложения и извлечение иконки из EXE средствами Windows. Все 20 тестов Desktop, сборка и lint прошли.\n\n**Запускать двойным кликом:**\n`C:\\Dev\\agentor\\target\\debug\\agentor-desktop.exe`");
                    fixtures::example(greeting.edited_reply("Use the graphical installer on Windows."))
                }
            };
            view.sync(Some(1), Some(shown), false, cx);
            view
        });
        let mut editor = |busy, commands| {
            let props = composer::Props {
                current: Some(1),
                sessions: vec![1],
                enabled: true,
                mode_enabled: true,
                busy,
                commands,
                workspace_files: commands.then(|| {
                    std::sync::Arc::new(vec![
                        "README.md".into(),
                        "docs/Design notes.md".into(),
                        "src/main.rs".into(),
                    ])
                }),
                mode: "ReadWrite".into(),
                model: busy.then(|| "example/long-context-instruct-preview".into()),
                profile: busy.then(|| "Workspace security reviewer".into()),
                models: vec![
                    agentor_desktop_model::composer::ModelOption {
                        key: "example/long-context-instruct-preview".into(),
                        configured_effort: Some(agentor_protocol::ReasoningEffort::Medium),
                        efforts: vec![
                            agentor_protocol::ReasoningEffort::Low,
                            agentor_protocol::ReasoningEffort::Medium,
                            agentor_protocol::ReasoningEffort::High,
                        ],
                    },
                    agentor_desktop_model::composer::ModelOption {
                        key: "example/fast".into(),
                        configured_effort: None,
                        efforts: vec![],
                    },
                ],
                profiles: vec!["Reviewer".into()],
                effort: busy.then_some(agentor_protocol::ReasoningEffort::High),
                // Saved and usable / saved and gone: both in the model menu.
                default_model: Some(agentor_desktop_model::default_model::Props {
                    saved: Some("example/very-long-reasoning-model-name-2026-12-preview".into()),
                    available: busy,
                    candidate: busy.then(|| "example/long-context-instruct-preview".into()),
                }),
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
                        composer::Event::Command(agentor_protocol::OperatorCommand::Trust(
                            agentor_protocol::TrustCommand::Status,
                        )) => "Workspace: undecided · Mode: read-write · Automatic workers: disabled for this launch",
                        composer::Event::Command(agentor_protocol::OperatorCommand::Trust(
                            agentor_protocol::TrustCommand::Grant(_),
                        )) => "Trust preview — no permissions changed",
                        composer::Event::Command(command) => command.name().description(),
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
        let worker_editor = editor(false, false);
        let running = editor(true, true);
        let editor = editor(false, true);
        let offers = decision_cards(agentor_desktop_model::next_model::examples(), cx);
        let default_offers = decision_cards(agentor_desktop_model::default_model::examples(), cx);
        let mut worker_tabs = Vec::new();
        for (index, id) in ["reviewer", "researcher", "unavailable", "saved-editor"]
            .into_iter()
            .enumerate()
        {
            let key = crate::agent_chat::Key {
                owner: 1,
                id: id.into(),
            };
            let chat = cx.new(|cx| {
                let mut chat = crate::agent_chat::Chat::new(w, cx);
                let phase = match index {
                    0 => SessionPhase::Running,
                    1 => {
                        SessionPhase::WaitingForAnswer(agentor_desktop_model::questions::example())
                    }
                    _ => SessionPhase::Idle,
                };
                let script = Script::default()
                    .turn()
                    .user("Review accessibility.")
                    .reply("I checked the navigation and contrast.")
                    .read("styles", "src/theme.rs")
                    .step();
                let (activity, script) = if index == 0 {
                    let ids = [QueueId::Input(1), QueueId::Input(2), QueueId::FollowUp(3)];
                    (queued(ids), script.writing("Reviewing keyboard focus…"))
                } else {
                    (Activity::default(), script)
                };
                let mut view = script.view(phase);
                view.state.instance_id = SessionInstanceId(100 + index as u64);
                view.state.agent_id = Some(id.into());
                let state = crate::session::AgentChatState {
                    available: index != 2,
                    archived: index == 3,
                    error: (index == 2).then(|| "This worker is no longer available.".into()),
                    activity,
                    view: (index != 2).then_some(view),
                    ..Default::default()
                };
                chat.sync(Some(&state), false, w, cx);
                chat
            });
            cx.subscribe_in(
                &chat,
                w,
                |this, chat, _: &crate::agent_chat::Event, w, cx| {
                    chat.update(cx, |chat, cx| chat.ack(None, w, cx));
                    this.feedback = "Subagent action preview — nothing sent".into();
                    cx.notify();
                },
            )
            .detach();
            worker_tabs.push((key, chat));
        }
        let worker_workspace = cx.new(|cx| crate::workspace::Workspace {
            panel: crate::workspace::Panel {
                project: "Example".into(),
                layout: crate::layout::Layout {
                    sidebar: false,
                    activity: Some(false),
                    ..Default::default()
                },
                attention: vec![agentor_desktop_model::notifications::Attention {
                    owner: worker_tabs[0].0.owner,
                    agent: worker_tabs[0].0.id.clone(),
                    instance: 1,
                    request: 1,
                    permission: false,
                    text: "Which checks should I run?".into(),
                }],
                notification: None,
                error: None,
                notice: None,
                show_dialog: true,
            },
            sessions: sessions.clone(),
            composer: worker_editor,
            conversation: conversation.clone(),
            inspector: cx.new(|cx| Inspector::new(w, cx)),
            active_agent: Some(worker_tabs[0].0.clone()),
            agent_tabs: worker_tabs,
            resize_preview: None,
        });
        cx.subscribe(&worker_workspace, |_, workspace, event, cx| {
            use crate::workspace::Event;
            workspace.update(cx, |view, cx| {
                match event {
                    Event::SelectAgent(key) => view.active_agent = Some(key.clone()),
                    Event::CloseAgent(key) => {
                        view.agent_tabs.retain(|(tab, _)| tab != key);
                        if view.active_agent.as_ref() == Some(key) {
                            view.active_agent = None;
                        }
                    }
                    Event::OpenSession(_) | Event::ShowMainChat => view.active_agent = None,
                    _ => return,
                }
                cx.notify();
            });
        })
        .detach();
        Self {
            _media: media,
            worker_workspace,
            sessions,
            conversation,
            editor,
            running,
            provider_setup: cx.new(|cx| crate::setup::Wizard::new(w, cx, true)),
            auth_setup: cx.new(|cx| crate::setup::Wizard::auth_preview(w, cx)),
            inspector: cx.new(|cx| Inspector::example(w, cx)),
            offers,
            default_offers,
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
            .child(heading().child("Tool details · expand a file, command or edit"))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .h(px(480.))
                    .w(px(660.))
                    .max_w_full()
                    .child(self.conversation.clone()),
            )
            .child(div().h(px(600.)).child(self.provider_setup.clone()))
            .child(heading().child("ChatGPT sign-in · waiting for browser"))
            .child(div().h(px(700.)).child(self.auth_setup.clone()))
            .child(heading().child("Background notifications"))
            .child(div().flex().flex_col().gap_2().py_2().children({
                use agentor_desktop_model::notifications::{Banner, Outcome::*};
                [Finished, Question, Failed]
                    .into_iter()
                    .enumerate()
                    .map(|(i, outcome)| {
                        crate::notification::card(
                            Banner {
                                number: i as i64 + 1,
                                outcome,
                                remaining: 2 - i,
                            },
                            Some(
                                [
                                    "Review the release",
                                    "Update the onboarding flow",
                                    "Build the macOS package",
                                ][i],
                            ),
                            |_, _, _| {},
                            |_, _, _| {},
                        )
                    })
            }))
            .child(
                row(HEADER)
                    .child(control("Default", IconName::Plus, false))
                    .child(control("Selected", IconName::Folder, true))
                    .child(send(false, false))
                    .child(send(true, true))
                    .child(self.feedback.clone()),
            )
            .child(
                div().flex().h(px(320.)).child(
                    div()
                        .bg(rgb(PANEL))
                        .w(px(SIDE))
                        .child(self.sessions.clone()),
                ),
            )
            .child(heading().child("Subagents · queue / question / unavailable"))
            .child(div().h(px(500.)).child(self.worker_workspace.clone()))
            .child(heading().child("Composer · editable / running"))
            .child(self.editor.clone())
            .child(
                div()
                    .w(px(crate::layout::MIN_CHAT))
                    .child(self.running.clone()),
            )
            .child(
                heading().child(
                    "One-time model · pending / accepted / sent / expired / conflict / failed",
                ),
            )
            .child(
                div()
                    .w(px(crate::layout::MIN_CHAT))
                    .children(self.offers.iter().cloned()),
            )
            .child(
                heading().child("Model of new chats · set / remove / saved / expired / conflict"),
            )
            .child(
                div()
                    .w(px(crate::layout::MIN_CHAT))
                    .children(self.default_offers.iter().cloned()),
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
