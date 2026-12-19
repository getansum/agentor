use super::{Action, Coordinator, Layout, State, mpsc};
use crate::contracts::{Attachment, Entry};
use gpui::{AppContext, TestAppContext};
use gpui_component::Root;

#[gpui::test]
fn editor_to_adapter_and_back(cx: &mut TestAppContext) {
    cx.update(gpui_component::init);
    cx.update(crate::commands::init);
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
        let layout = Layout {
            tabs: vec![1],
            ..Default::default()
        };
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
    cx.simulate_keystrokes("ctrl-k s e t t enter");
    cx.update(|_, cx| assert!(host.read(cx).settings.is_some()));
    cx.simulate_keystrokes("escape");
    cx.update(|_, cx| assert!(host.read(cx).settings.is_none()));
    cx.simulate_keystrokes("ctrl-k");
    cx.update(|_, cx| assert!(host.read(cx).palette.is_some()));
    cx.simulate_keystrokes("x escape");
    cx.update(|_, cx| assert!(host.read(cx).palette.is_none()));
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
    cx.simulate_keystrokes("ctrl-k r e f r e s h escape");
    assert!(rx.try_recv().is_err());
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
            assert_eq!(view.read(cx).panel.notification.unwrap().number, 2);
            view.update(cx, |_, cx| cx.emit(super::workspace::Event::OpenSession(2)));
        })
    });
    cx.run_until_parked();
    assert!(matches!(rx.try_recv(), Ok(Action::Preview(2))));
    cx.update(|_, cx| assert!(host.read(cx).palette.is_none()));
}

#[gpui::test]
fn saved_preview_survives_updates_and_failed_attach(cx: &mut TestAppContext) {
    use super::{Origin, workspace::Event};
    use agentor_runtime::interactive::SavedDialoguePage;
    use std::sync::Arc;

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
            host.navigate(crate::sessions::Event::Switch(2), w, cx);
            assert!(matches!(rx.try_recv(), Ok(Action::Preview(2))));
            state.ack = 1;
            state.preview = Some((
                2,
                Arc::new(SavedDialoguePage {
                    messages: vec![agentor_protocol::DialogueMessage::User("Saved".into())],
                    older: None,
                    total: 1,
                }),
            ));
            host.receive(state.clone(), w, cx);
            let page = host.view.read(cx).preview.clone().unwrap();
            assert_eq!(page.0, 2);
            assert_eq!(host.state.current, Some(1));
            host.dispatch(
                Action::Send("must not reach another session".into(), vec![]),
                Origin::Submit,
                w,
                cx,
            );
            assert!(rx.try_recv().is_err());
            host.shell(&Event::ContinueSession(2), w, cx);
            assert!(matches!(rx.try_recv(), Ok(Action::Switch(2))));
            state.ack = 2;
            state.error = Some("Cannot attach".into());
            host.receive(state.clone(), w, cx);
            assert_eq!(host.view.read(cx).preview, Some(page));
            assert!(!host.view.read(cx).preview_pending);
            host.shell(&Event::ContinueSession(2), w, cx);
            assert!(matches!(rx.try_recv(), Ok(Action::Switch(2))));
            state.ack = 3;
            state.preview = None;
            state.error = None;
            state.current = Some(2);
            host.receive(state, w, cx);
            assert!(host.view.read(cx).preview.is_none());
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
    let (_, cx) = cx.add_window_view(|w, cx| {
        let layout = Layout {
            tabs: vec![1],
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
        Root::new(host, w, cx)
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
