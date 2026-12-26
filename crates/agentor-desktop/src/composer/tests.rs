use super::{Composer, Event, Props};
use crate::contracts::Attachment;
use gpui::{AppContext, TestAppContext};
use gpui_component::Root;
use std::sync::mpsc;

fn ready() -> Props {
    Props {
        current: Some(1),
        sessions: vec![1, 2],
        enabled: true,
        ..Props::default()
    }
}

#[gpui::test]
fn multiline_editor_emits_text_and_pasted_image(cx: &mut TestAppContext) {
    cx.update(gpui_component::init);
    cx.update(super::init);
    let (tx, rx) = mpsc::channel();
    let mut editor = None;
    let (_, cx) = cx.add_window_view(|window, cx| {
        let view = cx.new(|cx| Composer::new(ready(), window, cx));
        cx.subscribe(&view, move |_, _, event: &Event, _| {
            tx.send(event.clone()).unwrap()
        })
        .detach();
        editor = Some(view.clone());
        Root::new(view, window, cx)
    });
    let view = editor.unwrap();
    cx.update(|window, cx| view.update(cx, |view, cx| view.focus(window, cx)));
    cx.run_until_parked();
    cx.simulate_keystrokes("a shift-enter b");
    cx.update(|_, cx| assert_eq!(view.read(cx).input.read(cx).value().as_ref(), "a\nb"));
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
    let Event::Send(text, images) = rx.try_recv().expect("Enter should dispatch") else {
        panic!("expected Send")
    };
    assert_eq!(text, "a\nb");
    assert!(matches!(images.as_slice(), [Attachment::Clipboard(data)] if data.as_ref() == bytes));
    cx.update(|window, cx| {
        view.update(cx, |view, cx| {
            assert_eq!(view.input.read(cx).value().as_ref(), "a\nb");
            view.sync(Props { ack: 1, ..ready() }, window, cx);
            assert!(view.input.read(cx).value().is_empty());
            assert!(view.vm.attachments().is_empty());
        })
    });
}

#[gpui::test]
fn completion_inserts_commands_and_attaches_fuzzy_file_matches(cx: &mut TestAppContext) {
    cx.update(gpui_component::init);
    cx.update(super::init);
    let (tx, rx) = mpsc::channel();
    let mut editor = None;
    let (_, cx) = cx.add_window_view(|window, cx| {
        let view = cx.new(|cx| {
            Composer::new(
                Props {
                    commands: true,
                    workspace_files: Some(std::sync::Arc::new(vec!["docs/Design notes.md".into()])),
                    ..ready()
                },
                window,
                cx,
            )
        });
        cx.subscribe(&view, move |_, _, event: &Event, _| {
            tx.send(event.clone()).unwrap()
        })
        .detach();
        editor = Some(view.clone());
        Root::new(view, window, cx)
    });
    let view = editor.unwrap();
    cx.update(|window, cx| {
        view.update(cx, |view, cx| {
            view.input
                .update(cx, |input, cx| input.set_value("/models-r", window, cx));
            view.focus(window, cx);
        })
    });
    cx.run_until_parked();
    cx.simulate_keystrokes("tab");
    cx.update(|window, cx| {
        view.update(cx, |view, cx| {
            assert_eq!(view.input.read(cx).value().as_ref(), "/models-reload");
            view.input.update(cx, |input, cx| {
                input.set_value("Проверь @dsnnts пожалуйста", window, cx);
                input.set_cursor_position(gpui_component::input::Position::new(0, 15), window, cx);
            });
        })
    });
    cx.simulate_resize(gpui::size(gpui::px(360.), gpui::px(480.)));
    cx.run_until_parked();
    let name = cx.debug_bounds("file-suggestion-name-0").unwrap();
    assert!(
        name.size.width >= gpui::px(100.),
        "reserve width for the file name"
    );
    cx.simulate_keystrokes("enter");
    assert!(rx.try_recv().is_err(), "completion must not send the draft");
    cx.simulate_keystrokes("enter");
    assert!(matches!(rx.try_recv(), Ok(Event::Send(text, files))
        if text == "Проверь  пожалуйста" && files == [Attachment::WorkspaceFile("docs/Design notes.md".into())]));
}

#[gpui::test]
fn compact_editor_places_submit_to_the_right_and_exposes_queue_when_busy(cx: &mut TestAppContext) {
    cx.update(gpui_component::init);
    let mut editor = None;
    let (_, cx) = cx.add_window_view(|window, cx| {
        let view = cx.new(|cx| {
            Composer::new(
                Props {
                    fixed_configuration: true,
                    ..ready()
                },
                window,
                cx,
            )
        });
        editor = Some(view.clone());
        Root::new(view, window, cx)
    });
    let view = editor.unwrap();
    cx.run_until_parked();
    let prompt = cx.debug_bounds("prompt").unwrap();
    let submit = cx.debug_bounds("submit").unwrap();
    assert!(prompt.right() <= submit.left());
    assert!(submit.top() < prompt.bottom() && prompt.top() < submit.bottom());
    assert!(cx.debug_bounds("queue").is_none());
    cx.update(|window, cx| {
        view.update(cx, |view, cx| {
            view.sync(
                Props {
                    busy: true,
                    fixed_configuration: true,
                    ..ready()
                },
                window,
                cx,
            );
        })
    });
    cx.run_until_parked();
    let queue = cx.debug_bounds("queue").unwrap();
    assert!(cx.debug_bounds("prompt").unwrap().right() <= queue.left());
    assert!(queue.right() <= cx.debug_bounds("submit").unwrap().left());
}

#[gpui::test]
fn drafts_survive_switch_and_edits_during_send(cx: &mut TestAppContext) {
    cx.update(gpui_component::init);
    let mut editor = None;
    let (_, cx) = cx.add_window_view(|window, cx| {
        let view = cx.new(|cx| Composer::new(ready(), window, cx));
        editor = Some(view.clone());
        Root::new(view, window, cx)
    });
    let view = editor.unwrap();
    cx.update(|window, cx| {
        view.update(cx, |view, cx| {
            view.input
                .update(cx, |input, cx| input.set_value("first", window, cx));
            view.sync(
                Props {
                    current: Some(2),
                    ..ready()
                },
                window,
                cx,
            );
            assert!(view.input.read(cx).value().is_empty());
            view.input
                .update(cx, |input, cx| input.set_value("second", window, cx));
            view.sync(ready(), window, cx);
            assert_eq!(view.input.read(cx).value().as_ref(), "first");
            view.submit(false, cx);
            view.sync(
                Props {
                    enabled: false,
                    ..ready()
                },
                window,
                cx,
            );
            view.input
                .update(cx, |input, cx| input.set_value("edited", window, cx));
            view.sync(Props { ack: 1, ..ready() }, window, cx);
            assert_eq!(view.input.read(cx).value().as_ref(), "edited");
        })
    });
}

/// The menu changes the model of new chats without choosing one for this chat.
#[gpui::test]
fn the_model_menu_changes_the_default_of_new_chats(cx: &mut TestAppContext) {
    use agentor_desktop_model::default_model;
    cx.update(gpui_component::init);
    let (tx, rx) = mpsc::channel();
    let long = "example/very-long-reasoning-model-name-2026-12-preview";
    let props = Props {
        default_model: Some(default_model::Props {
            saved: Some("example/saved".into()),
            available: false,
            candidate: Some(long.into()),
        }),
        ..ready()
    };
    let (_, cx) = cx.add_window_view(|window, cx| {
        let view = cx.new(|cx| Composer::new(props, window, cx));
        cx.subscribe(&view, move |_, _, event: &Event, _| {
            tx.send(event.clone()).unwrap()
        })
        .detach();
        Root::new(view, window, cx)
    });
    for (action, expected) in [
        (
            "default-model-action-0",
            default_model::Change::Set(long.into()),
        ),
        ("default-model-action-1", default_model::Change::Reset),
    ] {
        cx.run_until_parked();
        let open = cx.debug_bounds("choose-model").unwrap();
        cx.simulate_click(open.center(), Default::default());
        cx.run_until_parked();
        let menu = cx.debug_bounds("default-model-menu").unwrap();
        let button = cx.debug_bounds(action).unwrap();
        assert!(button.right() <= menu.right() && button.bottom() <= menu.bottom());
        cx.simulate_click(button.center(), Default::default());
        let Ok(Event::DefaultModel(change)) = rx.try_recv() else {
            panic!("expected a change of the default model")
        };
        assert_eq!(change, expected);
        assert!(rx.try_recv().is_err());
    }
}
