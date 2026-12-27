use super::{Action, Coordinator, Layout, State, mpsc};
use crate::contracts::{Attachment, Entry};
use gpui::{AppContext, TestAppContext};
use gpui_component::Root;

#[gpui::test]
fn editor_to_adapter_and_back(cx: &mut TestAppContext) {
    cx.update(gpui_component::init);
    cx.update(crate::composer::init);
    let (tx, mut rx) = mpsc::channel(1);
    let mut host = None;
    let state = State {
        current: Some(1),
        entries: vec![Entry {
            number: 1,
            title: "Test".into(),
            busy: false,
            waiting: false,
        }],
        ..State::default()
    };
    let (_, cx) = cx.add_window_view(|w, cx| {
        let layout = Layout::default();
        let coordinator = cx.new(|cx| Coordinator::bind("test".into(), layout, tx, w, cx));
        coordinator.update(cx, |host, cx| host.receive(state.clone(), w, cx));
        host = Some(coordinator.clone());
        Root::new(coordinator, w, cx)
    });
    let host = host.expect("window created");
    cx.update(|w, cx| {
        let editor = host.read(cx).view.read(cx).composer.clone();
        editor.update(cx, |input, cx| input.focus(w, cx));
    });
    cx.run_until_parked();
    cx.simulate_keystrokes("a shift-enter b");
    cx.simulate_keystrokes(if cfg!(target_os = "macos") {
        "cmd-,"
    } else {
        "ctrl-,"
    });
    assert!(rx.try_recv().is_err());
    let bytes = vec![137, 80, 78, 71];
    cx.update(|_, cx| {
        let image = gpui::Image::from_bytes(gpui::ImageFormat::Png, bytes.clone());
        cx.write_to_clipboard(gpui::ClipboardItem::new_image(&image));
    });
    cx.simulate_keystrokes(if cfg!(target_os = "macos") {
        "cmd-v"
    } else {
        "ctrl-v"
    });
    cx.simulate_keystrokes("enter");
    let Action::Send(text, images) = rx.try_recv().expect("Enter should dispatch") else {
        panic!("expected Send")
    };
    assert_eq!(text, "a\nb");
    assert!(matches!(images.as_slice(),[Attachment::Clipboard(data)] if data.as_ref()==bytes));
    cx.update(|w, cx| {
        host.update(cx, |host, cx| {
            host.receive(State { ack: 1, ..state }, w, cx)
        })
    });
    cx.simulate_keystrokes("enter");
    assert!(rx.try_recv().is_err());
    cx.run_until_parked();
    let chat = cx.debug_bounds("chat-column").unwrap();
    let prompt = cx.debug_bounds("prompt").unwrap();
    cx.update(|w, cx| {
        host.update(cx, |host, cx| {
            let mut state = host.state.clone();
            state.ack = 2;
            state.entries.push(Entry {
                number: 2,
                title: "Background".into(),
                busy: false,
                waiting: false,
            });
            state.inbox.finished(2, true);
            host.receive(state, w, cx);
            let view = &host.view;
            let (banner, title) = view.read(cx).panel.notification.as_ref().unwrap();
            assert_eq!(banner.number, 2);
            assert_eq!(title.as_deref(), Some("Background"));
        })
    });
    cx.run_until_parked();
    assert_eq!(cx.debug_bounds("chat-column"), Some(chat));
    assert_eq!(cx.debug_bounds("prompt"), Some(prompt));
    let dismiss = cx.debug_bounds("dismiss-background-notification").unwrap();
    cx.simulate_click(dismiss.center(), Default::default());
    cx.run_until_parked();
    assert!(matches!(rx.try_recv(), Ok(Action::DismissNotification(2))));
    assert!(rx.try_recv().is_err());
    cx.update(|w, cx| {
        host.update(cx, |host, cx| {
            let mut state = host.state.clone();
            state.ack += 1;
            state.inbox.dismiss(2);
            host.receive(state, w, cx);
            assert_eq!(host.state.current, Some(1));
            assert!(host.view.read(cx).panel.notification.is_none());
        });
    });
    cx.run_until_parked();
    assert_eq!(cx.debug_bounds("chat-column"), Some(chat));
    assert_eq!(cx.debug_bounds("prompt"), Some(prompt));
    cx.update(|w, cx| {
        host.update(cx, |host, cx| {
            let mut state = host.state.clone();
            state.inbox.finished(2, false);
            host.receive(state, w, cx);
        });
    });
    cx.run_until_parked();
    let open = cx.debug_bounds("open-background-notification").unwrap();
    cx.simulate_click(open.center(), Default::default());
    cx.run_until_parked();
    assert!(matches!(rx.try_recv(), Ok(Action::Switch(2))));
}

#[gpui::test]
fn slash_command_targets_the_current_session(cx: &mut TestAppContext) {
    use agentor_protocol::OperatorCommand;

    cx.update(gpui_component::init);
    cx.update(crate::composer::init);
    let (tx, mut rx) = mpsc::channel(1);
    let mut host = None;
    let state = State {
        current: Some(3),
        entries: vec![Entry {
            number: 3,
            title: "Test".into(),
            busy: false,
            waiting: false,
        }],
        ..State::default()
    };
    let (_, cx) = cx.add_window_view(|w, cx| {
        let coordinator =
            cx.new(|cx| Coordinator::bind("test".into(), Layout::default(), tx, w, cx));
        coordinator.update(cx, |host, cx| host.receive(state.clone(), w, cx));
        host = Some(coordinator.clone());
        Root::new(coordinator, w, cx)
    });
    let host = host.unwrap();
    let run = |cx: &mut gpui::VisualTestContext| {
        cx.update(|_, cx| {
            let editor = host.read(cx).view.read(cx).composer.clone();
            editor.update(cx, |_, cx| {
                cx.emit(crate::composer::Event::Command(OperatorCommand::Compact));
            });
        });
    };
    run(cx);
    assert!(matches!(
        rx.try_recv(),
        Ok(Action::Command(3, OperatorCommand::Compact))
    ));
    cx.update(|w, cx| {
        host.update(cx, |host, cx| {
            host.receive(
                State {
                    ack: 1,
                    error: Some("Model unavailable".into()),
                    ..state.clone()
                },
                w,
                cx,
            );
        })
    });
    run(cx);
    assert!(matches!(
        rx.try_recv(),
        Ok(Action::Command(3, OperatorCommand::Compact))
    ));
}

#[gpui::test]
fn trust_grant_requires_confirmation_for_the_same_session(cx: &mut TestAppContext) {
    use agentor_protocol::{OperatorCommand, SessionInstanceId, TrustCommand, TrustScope};

    cx.update(gpui_component::init);
    cx.update(crate::composer::init);
    let (tx, mut rx) = mpsc::channel(1);
    let mut host = None;
    let instance = SessionInstanceId(10);
    let project = tempfile::tempdir().unwrap();
    let state = State {
        current: Some(3),
        instance: Some(instance),
        media_root: Some(project.path().to_owned()),
        ..State::default()
    };
    let (_, window) = cx.add_window_view(|w, cx| {
        let coordinator =
            cx.new(|cx| Coordinator::bind("test".into(), Layout::default(), tx, w, cx));
        coordinator.update(cx, |host, cx| host.receive(state.clone(), w, cx));
        host = Some(coordinator.clone());
        Root::new(coordinator, w, cx)
    });
    let host = host.unwrap();
    let run = |window: &mut gpui::VisualTestContext, trust| {
        window.update(|_, cx| {
            let editor = host.read(cx).view.read(cx).composer.clone();
            editor.update(cx, |_, cx| {
                cx.emit(crate::composer::Event::Command(OperatorCommand::Trust(
                    trust,
                )));
            });
        });
        window.run_until_parked();
    };
    run(window, TrustCommand::Status);
    assert!(!window.has_pending_prompt());
    assert!(matches!(
        rx.try_recv(),
        Ok(Action::Command(
            3,
            OperatorCommand::Trust(TrustCommand::Status)
        ))
    ));
    window.update(|w, cx| {
        host.update(cx, |host, cx| {
            host.receive(
                State {
                    ack: 1,
                    ..state.clone()
                },
                w,
                cx,
            )
        })
    });

    for (answer, stale) in [("Cancel", false), ("Trust", true), ("Trust", false)] {
        run(window, TrustCommand::Grant(TrustScope::Session));
        assert!(window.has_pending_prompt());
        assert!(rx.try_recv().is_err());
        if stale {
            window.update(|w, cx| {
                host.update(cx, |host, cx| {
                    host.receive(
                        State {
                            ack: 1,
                            instance: Some(SessionInstanceId(11)),
                            ..state.clone()
                        },
                        w,
                        cx,
                    )
                })
            });
        }
        window.simulate_prompt_answer(answer);
        window.run_until_parked();
        if answer == "Cancel" || stale {
            assert!(rx.try_recv().is_err());
        } else {
            assert!(matches!(
                rx.try_recv(),
                Ok(Action::GrantConfirmedTrust(
                    SessionInstanceId(11),
                    TrustScope::Session
                ))
            ));
        }
    }
}

#[gpui::test]
fn recovery_notice_close_reaches_the_adapter_for_its_session(cx: &mut TestAppContext) {
    use agentor_desktop_model::conversation::RecoveryNotice;
    use agentor_protocol::{SessionInstanceId, SessionPhase};

    cx.update(gpui_component::init);
    let (tx, mut rx) = mpsc::channel(1);
    let mut host = None;
    let state = State {
        current: Some(3),
        recovery: RecoveryNotice {
            interrupted_turns: 1,
            unknown_actions: 0,
        },
        view: Some({
            let mut view =
                agentor_desktop_model::fixtures::Conversation::default().view(SessionPhase::Idle);
            view.state.instance_id = SessionInstanceId(3);
            view
        }),
        ..State::default()
    };
    let (_, cx) = cx.add_window_view(|w, cx| {
        let coordinator =
            cx.new(|cx| Coordinator::bind("test".into(), Layout::default(), tx, w, cx));
        coordinator.update(cx, |host, cx| host.receive(state.clone(), w, cx));
        host = Some(coordinator.clone());
        Root::new(coordinator, w, cx)
    });
    let host = host.expect("window created");
    cx.run_until_parked();
    let dismiss = cx.debug_bounds("dismiss-recovery").expect("close button");
    cx.simulate_click(dismiss.center(), Default::default());
    cx.run_until_parked();
    assert!(matches!(rx.try_recv(), Ok(Action::DismissRecovery(3))));
    assert!(rx.try_recv().is_err());
    // A second click waits for the worker's acknowledgement like any other action.
    assert!(cx.update(|_, cx| host.read(cx).delivery.pending()));
    cx.update(|w, cx| {
        host.update(cx, |host, cx| {
            let confirmed = State {
                ack: 1,
                recovery: RecoveryNotice::default(),
                ..state.clone()
            };
            host.receive(confirmed, w, cx);
            assert_eq!(host.state.recovery, RecoveryNotice::default());
        });
    });
    // GPUI repaints a dirty window before dispatching the next key event.
    cx.simulate_keystrokes("escape");
    cx.run_until_parked();
    // The rendered frame keeps stale debug selectors, so assert the confirmed
    // model state instead of the removed element's bounds.
    assert_eq!(
        cx.update(|_, cx| host
            .read(cx)
            .view
            .read(cx)
            .conversation
            .read(cx)
            .current_recovery()),
        agentor_desktop_model::conversation::RecoveryNotice::default()
    );
}

#[gpui::test]
fn saved_session_switch_can_retry_after_error(cx: &mut TestAppContext) {
    use crate::sessions::Event;

    cx.update(gpui_component::init);
    let dir = tempfile::tempdir().unwrap();
    let (tx, mut rx) = mpsc::channel(2);
    let (_, cx) = cx.add_window_view(|w, cx| {
        let host = cx.new(|cx| Coordinator::bind(dir.path().into(), Layout::default(), tx, w, cx));
        host.update(cx, |host, cx| {
            let mut state = State {
                current: Some(1),
                entries: (1..=2)
                    .map(|number| Entry {
                        number,
                        title: format!("Session {number}"),
                        busy: false,
                        waiting: false,
                    })
                    .collect(),
                ..State::default()
            };
            host.receive(state.clone(), w, cx);
            host.navigate(Event::Switch(2), w, cx);
            assert!(matches!(rx.try_recv(), Ok(Action::Switch(2))));
            assert!(host.delivery.pending());
            state.ack = 1;
            state.error = Some("Cannot open session".into());
            host.receive(state.clone(), w, cx);
            assert_eq!(host.state.current, Some(1));
            assert!(!host.delivery.pending());
            assert!(host.view.read(cx).panel.error.is_none());
            assert_eq!(
                host.view.read(cx).conversation.read(cx).current_error(),
                state.error.as_deref()
            );

            host.navigate(Event::Switch(2), w, cx);
            assert!(matches!(rx.try_recv(), Ok(Action::Switch(2))));
            state.ack = 2;
            state.error = None;
            state.current = Some(2);
            host.receive(state, w, cx);
            assert_eq!(host.state.current, Some(2));
            assert!(host.view.read(cx).panel.show_dialog);
            assert_eq!(
                host.view.read(cx).conversation.read(cx).current_error(),
                None
            );
            assert!(rx.try_recv().is_err());
        });
        Root::new(host, w, cx)
    });
    cx.run_until_parked();
}

#[gpui::test]
fn composer_fits_between_visible_panels(cx: &mut TestAppContext) {
    use gpui::{px, size};
    cx.update(gpui_component::init);
    let (tx, _rx) = mpsc::channel(1);
    let mut workspace_host = None;
    let (_, cx) = cx.add_window_view(|w, cx| {
        let layout = Layout {
            activity: Some(true),
            ..Default::default()
        };
        let host = cx.new(|cx| Coordinator::bind("project".into(), layout, tx, w, cx));
        host.update(cx, |host, cx| {
            host.receive(
                State {
                    current: Some(1),
                    entries: vec![Entry {
                        number: 1,
                        title: "Title".repeat(60),
                        busy: false,
                        waiting: false,
                    }],
                    mode: "ReadOnly".into(),
                    model: Some("model".repeat(30)),
                    profile: Some("profile".repeat(24)),
                    error: Some("error\n".repeat(40)),
                    ..Default::default()
                },
                w,
                cx,
            )
        });
        workspace_host = Some(host.clone());
        Root::new(host, w, cx)
    });
    let host = workspace_host.unwrap();
    cx.simulate_resize(size(px(1440.), px(900.)));
    cx.run_until_parked();
    let projects = cx.debug_bounds("projects-header").unwrap();
    let chat = cx.debug_bounds("chat-column").unwrap();
    let error = cx.debug_bounds("conversation-error").unwrap();
    let prompt = cx.debug_bounds("prompt").unwrap();
    assert!(error.top() >= chat.top() && error.bottom() <= prompt.top());
    assert!(error.size.height <= px(180.));
    let add_folder = cx.debug_bounds("add-project-folder").unwrap();
    let toggle_projects = cx.debug_bounds("toggle-projects").unwrap();
    let toggle_activity = cx.debug_bounds("toggle-activity").unwrap();
    assert!(projects.left() < px(20.), "{projects:?}");
    assert!(add_folder.right() <= projects.right() && add_folder.top() >= projects.top());
    assert!(toggle_projects.right() <= toggle_activity.left());
    assert!(toggle_projects.bottom() <= projects.top());

    cx.simulate_click(toggle_projects.center(), Default::default());
    cx.run_until_parked();
    cx.update(|_, cx| {
        let panel = &host.read(cx).view.read(cx).panel;
        assert!(!panel.layout.sidebar);
        assert_eq!(panel.layout.activity, Some(true));
    });
    assert!(cx.debug_bounds("chat-column").unwrap().left() < chat.left());
    cx.simulate_click(toggle_activity.center(), Default::default());
    cx.run_until_parked();
    cx.update(|_, cx| {
        assert_eq!(
            host.read(cx).view.read(cx).panel.layout.activity,
            Some(false)
        );
    });
    assert!(cx.debug_bounds("chat-column").unwrap().right() > chat.right());
    cx.simulate_click(toggle_projects.center(), Default::default());
    cx.simulate_click(toggle_activity.center(), Default::default());
    cx.run_until_parked();
    cx.update(|_, cx| {
        let panel = &host.read(cx).view.read(cx).panel;
        assert!(panel.layout.sidebar);
        assert_eq!(panel.layout.activity, Some(true));
    });

    for (width, height) in [(1440., 900.), (780., 480.), (960., 600.)] {
        cx.simulate_resize(size(px(width), px(height)));
        cx.run_until_parked();
        // Finish the post-resize layout before measuring the closed toolbar.
        cx.update(|w, _| w.refresh());
        cx.run_until_parked();
        let chat = cx.debug_bounds("chat-column").unwrap();
        let prompt = cx.debug_bounds("prompt").unwrap();
        let submit = cx.debug_bounds("submit").unwrap();
        let model = cx.debug_bounds("model").unwrap();
        let profile = cx.debug_bounds("profile").unwrap();
        assert!(prompt.size.width >= px(300.), "{prompt:?}");
        let mode = cx.debug_bounds("mode").unwrap();
        assert!(mode.right() <= model.left());
        assert!(model.right() <= profile.left() && profile.right() <= submit.left());
        for field in [mode, model, profile] {
            cx.simulate_click(field.center(), Default::default());
            cx.run_until_parked();
            assert_eq!(cx.debug_bounds("prompt").unwrap(), prompt);
            assert_eq!(cx.debug_bounds("submit").unwrap(), submit);
            cx.simulate_keystrokes("escape");
        }
        assert!(
            submit.right() <= chat.right()
                && chat.right() <= px(width - 210.)
                && submit.bottom() <= px(height - 24.),
            "{width}: {chat:?} {prompt:?} {model:?} {profile:?} {submit:?}"
        );
    }
}

#[gpui::test]
fn switching_sessions_keeps_both_sidebar_widths(cx: &mut TestAppContext) {
    use agentor_desktop_model::{activity, context};
    use gpui::{MouseButton, point, px, size};

    cx.update(gpui_component::init);
    let dir = tempfile::tempdir().unwrap();
    let mut coordinator = None;
    let (_, window) = cx.add_window_view(|w, cx| {
        let layout = Layout {
            left: 260.,
            right: 280.,
            ..Layout::default()
        };
        let host = cx.new(|cx| Coordinator::bind(dir.path().into(), layout, None, w, cx));
        coordinator = Some(host.clone());
        Root::new(host, w, cx)
    });
    let host = coordinator.unwrap();
    let mut state = State {
        entries: ["Short".into(), "Long session title ".repeat(50)]
            .into_iter()
            .enumerate()
            .map(|(i, title)| Entry {
                number: i as i64 + 1,
                title,
                busy: false,
                waiting: false,
            })
            .collect(),
        ..State::default()
    };
    let mut switch = |window: &mut gpui::VisualTestContext, current| {
        state.current = Some(current);
        state.context = if current == 2 {
            context::Props::Ready(context::Report {
                estimated_input: Some(278_400),
                input_budget: Some(461_100),
                window: Some(500_000),
                parts: vec![
                    (context::Kind::Messages, 260_000),
                    (context::Kind::Results, 18_400),
                ],
                ..Default::default()
            })
        } else {
            context::Props::default()
        };
        state.goal = (current == 2).then(|| activity::Goal {
            outcome: "A long goal describing the current work. ".repeat(12),
            status: activity::GoalStatus::Active,
            criteria: vec![],
        });
        window.update(|w, cx| {
            host.update(cx, |host, cx| host.receive(state.clone(), w, cx));
            w.refresh();
        });
        window.run_until_parked();
        window.debug_bounds("chat-column").unwrap()
    };

    for (width, expected_right) in [(1400., 1120.), (1000., 1000.)] {
        window.simulate_resize(size(px(width), px(600.)));
        for session in [1, 2, 1] {
            let chat = switch(window, session);
            let projects = window.debug_bounds("projects-panel").unwrap();
            assert_eq!(projects.size.width, px(260.));
            assert_eq!(projects.right(), chat.left());
            assert_eq!(chat.left(), px(260.));
            assert_eq!(chat.right(), px(expected_right));
            if width >= 1160. {
                let activity = window.debug_bounds("activity-panel").unwrap();
                assert_eq!(activity.left(), chat.right());
                assert_eq!(activity.size.width, px(280.));
            }
        }
    }

    let drag = |window: &mut gpui::VisualTestContext, x, y, delta: f32| {
        let divider = point(x, y);
        let button = MouseButton::Left;
        let mods = Default::default();
        let end = divider + point(px(delta), px(0.));
        window.simulate_mouse_move(divider, None, mods);
        window.simulate_mouse_down(divider, button, mods);
        window.simulate_mouse_move(
            divider + point(px(delta.signum() * 10.), px(0.)),
            button,
            mods,
        );
        window.run_until_parked();
        window.simulate_mouse_move(end, button, mods);
        window.run_until_parked();
        let preview = window.debug_bounds("chat-column").unwrap();
        window.simulate_mouse_up(end, button, mods);
        window.run_until_parked();
        assert_eq!(window.debug_bounds("chat-column"), Some(preview));
    };
    window.simulate_resize(size(px(1400.), px(600.)));
    let chat = switch(window, 1);
    drag(window, chat.right(), chat.center().y, -50.);
    let chat = switch(window, 2);
    assert_eq!((chat.left(), chat.right()), (px(260.), px(1070.)));
    drag(window, chat.left(), chat.center().y, 50.);
    let chat = switch(window, 1);
    assert_eq!((chat.left(), chat.right()), (px(310.), px(1070.)));

    window.simulate_resize(size(px(900.), px(600.)));
    switch(window, 2);
    let toggle = window.debug_bounds("toggle-activity").unwrap().center();
    window.simulate_click(toggle, Default::default());
    let chat = switch(window, 2);
    assert_eq!((chat.left(), chat.right()), (px(310.), px(670.)));
    drag(window, chat.left(), chat.center().y, -60.);
    window.simulate_resize(size(px(1400.), px(600.)));
    let chat = switch(window, 1);
    // Dragging Projects while Activity is temporarily squeezed must not save its fitted width.
    assert_eq!((chat.left(), chat.right()), (px(250.), px(1070.)));
}

#[gpui::test]
fn busy_worker_draft_survives_failure_and_parent_navigation(cx: &mut TestAppContext) {
    use crate::{agent_chat::Key, session::AgentChatState, workspace};
    use agentor_desktop_model::activity::{QueueId, QueuedMessage};
    use agentor_protocol::{SessionInstanceId, SessionPhase};
    use gpui::{px, size};

    cx.update(gpui_component::init);
    let dir = tempfile::tempdir().unwrap();
    let (tx, mut rx) = mpsc::channel(1);
    let key = Key {
        owner: 1,
        id: "worker".into(),
    };
    let instance = SessionInstanceId(42);
    let mut state = State {
        current: Some(1),
        entries: vec![Entry {
            number: 1,
            title: "Parent".into(),
            busy: false,
            waiting: false,
        }],
        ..Default::default()
    };
    let mut worker = AgentChatState {
        available: true,
        view: Some({
            let mut view = agentor_desktop_model::fixtures::Conversation::default()
                .turn()
                .step()
                .writing("Working…")
                .view(SessionPhase::Running);
            view.state.instance_id = instance;
            view.state.agent_id = Some(key.id.clone());
            view
        }),
        ..Default::default()
    };
    let mut coordinator = None;
    let (_, cx) = cx.add_window_view(|w, cx| {
        let host = cx.new(|cx| Coordinator::bind(dir.path().into(), Layout::default(), tx, w, cx));
        host.update(cx, |host, cx| {
            host.receive(state.clone(), w, cx);
        });
        coordinator = Some(host.clone());
        Root::new(host, w, cx)
    });
    let host = coordinator.unwrap();
    cx.run_until_parked();
    assert!(cx.debug_bounds("main-chat-tab").is_none());
    cx.update(|w, cx| host.update(cx, |host, cx| host.open_agent(key.id.clone(), w, cx)));
    assert!(matches!(rx.try_recv(), Ok(Action::WatchAgent(k, true)) if k == key));
    state.ack = 1;
    state.agent_chats.insert(key.clone(), worker.clone());
    cx.update(|w, cx| host.update(cx, |host, cx| host.receive(state.clone(), w, cx)));
    cx.simulate_resize(size(px(1400.), px(900.)));
    cx.run_until_parked();
    state.entries.push(Entry {
        number: 2,
        title: "Other".into(),
        busy: false,
        waiting: false,
    });
    state.current = Some(2);
    cx.update(|w, cx| host.update(cx, |host, cx| host.receive(state.clone(), w, cx)));
    cx.run_until_parked();
    cx.update(|_, cx| {
        let view = host.read(cx).view.read(cx);
        assert!(view.active_agent.is_none());
    });
    state.current = Some(1);
    cx.update(|w, cx| host.update(cx, |host, cx| host.receive(state.clone(), w, cx)));
    cx.run_until_parked();
    assert!(cx.debug_bounds("worker-tab-1-worker").is_some());
    assert!(rx.try_recv().is_err());
    cx.update(|w, cx| host.update(cx, |host, cx| host.open_agent(key.id.clone(), w, cx)));
    cx.run_until_parked();
    let header = cx.debug_bounds("worker-header").unwrap();
    assert!(cx.debug_bounds("worker-tab-1-worker").unwrap().bottom() <= header.top());
    cx.update(|w, cx| {
        let chat = host.read(cx).view.read(cx).agent_tabs[0].1.clone();
        chat.update(cx, |chat, cx| chat.focus(w, cx));
    });
    cx.simulate_keystrokes("a enter");
    assert!(
        matches!(rx.try_recv(), Ok(Action::SendAgent(k, i, text)) if k == key && i == instance && text == "a")
    );
    state.ack = 2;
    state.agent_ack_error = Some("Queue unavailable".into());
    cx.update(|w, cx| {
        host.update(cx, |host, cx| {
            host.receive(state.clone(), w, cx);
            assert!(host.view.read(cx).panel.error.is_none());
        })
    });
    cx.run_until_parked();
    let main = cx.debug_bounds("main-chat-tab").unwrap();
    let subagent = cx.debug_bounds("worker-tab-1-worker").unwrap();
    assert_eq!(main.top(), subagent.top());
    cx.simulate_click(main.center(), Default::default());
    cx.run_until_parked();
    cx.update(|_, cx| assert!(host.read(cx).view.read(cx).active_agent.is_none()));
    assert!(rx.try_recv().is_err());
    cx.update(|w, cx| {
        host.update(cx, |host, cx| {
            host.shell(&workspace::Event::SelectAgent(key.clone()), w, cx)
        })
    });
    cx.run_until_parked();
    cx.update(|w, cx| {
        let chat = host.read(cx).view.read(cx).agent_tabs[0].1.clone();
        chat.update(cx, |chat, cx| chat.focus(w, cx));
    });
    cx.simulate_keystrokes("enter");
    assert!(
        matches!(rx.try_recv(), Ok(Action::SendAgent(k, i, text)) if k == key && i == instance && text == "a")
    );
    state.ack = 3;
    state.agent_ack_error = None;
    worker.activity.queued.push(QueuedMessage {
        id: QueueId::FollowUp(7),
        text: "a".into(),
        images: 0,
    });
    state.agent_chats.insert(key.clone(), worker);
    cx.update(|w, cx| host.update(cx, |host, cx| host.receive(state, w, cx)));
    cx.simulate_keystrokes("enter");
    assert!(rx.try_recv().is_err());
    cx.update(|w, cx| {
        host.update(cx, |host, cx| {
            host.shell(&workspace::Event::CloseAgent(key.clone()), w, cx);
            let view = host.view.read(cx);
            assert!(view.agent_tabs.is_empty() && view.active_agent.is_none());
        })
    });
    assert!(matches!(rx.try_recv(), Ok(Action::WatchAgent(k, false)) if k == key));
    assert!(rx.try_recv().is_err());
}

/// The decision is a typed action of its own, addressed to the instance that
/// made the offer; it is neither an answer nor a message.
#[gpui::test]
fn a_model_decision_reaches_the_adapter_and_a_refused_message_returns(cx: &mut TestAppContext) {
    use agentor_desktop_model::{
        contracts::Unsent,
        next_model::{Choice, examples},
    };
    cx.update(gpui_component::init);
    let (tx, mut rx) = mpsc::channel(1);
    let mut host = None;
    let entry = |number, title: &str| Entry {
        number,
        title: title.into(),
        busy: false,
        waiting: false,
    };
    let state = State {
        current: Some(1),
        entries: vec![entry(1, "Offer"), entry(2, "Other")],
        offer: examples().into_iter().next(),
        ..State::default()
    };
    let (_, cx) = cx.add_window_view(|w, cx| {
        let coordinator =
            cx.new(|cx| Coordinator::bind("test".into(), Layout::default(), tx, w, cx));
        coordinator.update(cx, |host, cx| host.receive(state.clone(), w, cx));
        host = Some(coordinator.clone());
        Root::new(coordinator, w, cx)
    });
    let host = host.expect("window created");
    cx.run_until_parked();
    let button = cx
        .debug_bounds("next-model-Use")
        .expect("the offer is shown");
    cx.simulate_click(button.center(), Default::default());
    cx.run_until_parked();
    let Ok(Action::NextModel(decision)) = rx.try_recv() else {
        panic!("expected a model decision")
    };
    assert_eq!(decision.choice, Choice::Use);
    assert_eq!(decision.target, examples()[0].target);

    // Another session has no offer: the card leaves with its session.
    cx.update(|w, cx| {
        host.update(cx, |host, cx| {
            host.receive(
                State {
                    ack: 1,
                    current: Some(2),
                    offer: None,
                    ..state.clone()
                },
                w,
                cx,
            )
        })
    });
    cx.run_until_parked();
    // `debug_bounds` outlives the element, so the click shows it is gone.
    cx.simulate_click(button.center(), Default::default());
    cx.run_until_parked();
    assert!(rx.try_recv().is_err());

    // The accepted choice comes back with it, and a refused message returns
    // to the draft of the session it was written in.
    cx.update(|w, cx| {
        host.update(cx, |host, cx| {
            host.receive(
                State {
                    ack: 1,
                    offer: examples().into_iter().nth(1),
                    unsent: Some(Unsent {
                        sequence: 1,
                        session: 1,
                        text: "refused".into(),
                        attachments: vec![],
                    }),
                    ..state.clone()
                },
                w,
                cx,
            );
            let editor = host.view.read(cx).composer.clone();
            editor.update(cx, |input, cx| input.focus(w, cx));
        })
    });
    cx.run_until_parked();
    assert!(cx.debug_bounds("next-model-Cancel").is_some());
    cx.simulate_keystrokes("enter");
    let Ok(Action::Send(text, _)) = rx.try_recv() else {
        panic!("expected the returned draft")
    };
    assert_eq!(text, "refused");
}

/// The setting's card and the menu send typed actions of their own; neither
/// is taken for a one-time model, an answer or a message.
#[gpui::test]
fn a_default_model_decision_reaches_the_adapter(cx: &mut TestAppContext) {
    use agentor_desktop_model::{default_model, next_model::Choice};
    cx.update(gpui_component::init);
    let (tx, mut rx) = mpsc::channel(1);
    let state = State {
        current: Some(1),
        entries: vec![Entry {
            number: 1,
            title: "Offer".into(),
            busy: false,
            waiting: false,
        }],
        default_model_offer: default_model::examples().into_iter().next(),
        ..State::default()
    };
    let mut host = None;
    let (_, cx) = cx.add_window_view(|w, cx| {
        let coordinator =
            cx.new(|cx| Coordinator::bind("test".into(), Layout::default(), tx, w, cx));
        coordinator.update(cx, |host, cx| host.receive(state, w, cx));
        host = Some(coordinator.clone());
        Root::new(coordinator, w, cx)
    });
    cx.run_until_parked();
    let button = cx.debug_bounds("default-model-Save").unwrap();
    cx.simulate_click(button.center(), Default::default());
    cx.run_until_parked();
    let Ok(Action::DecideDefaultModel(decision)) = rx.try_recv() else {
        panic!("expected a decision on the setting")
    };
    assert_eq!(decision.choice, Choice::Save);
    assert_eq!(decision.target, default_model::examples()[0].target);
    drop(host);
}
