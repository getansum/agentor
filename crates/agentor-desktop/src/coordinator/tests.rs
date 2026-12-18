use super::{Action, Coordinator, Layout, State, mpsc};
use crate::contracts::{Attachment, Entry};
use gpui::{AppContext, TestAppContext};
use gpui_component::Root;

#[gpui::test]
fn editor_to_adapter_and_back(cx: &mut TestAppContext) {
    cx.update(gpui_component::init);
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
        let coordinator = cx.new(|cx| Coordinator::bind("test".into(), vec![], layout, tx, w, cx));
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
}
