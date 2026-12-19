use super::{Action, Coordinator, Folders, Layout};
use gpui::AppContext;

#[gpui::test]
fn session_number_is_local_to_folder(cx: &mut gpui::TestAppContext) {
    cx.update(gpui_component::init);
    let (folders, cx) = cx.add_window_view(|_, _| Folders {
        hosts: vec![],
        active: 0,
        recent: vec![],
    });
    let mut receivers = vec![];
    cx.update(|w, cx| {
        folders.update(cx, |folders, cx| {
            for path in ["first", "second"] {
                let (send, recv) = tokio::sync::mpsc::channel(8);
                receivers.push(recv);
                let host =
                    cx.new(|cx| Coordinator::bind(path.into(), Layout::default(), send, w, cx));
                host.update(cx, |host, cx| {
                    host.state
                        .entries
                        .push(agentor_desktop_model::contracts::Entry {
                            number: 1,
                            title: path.into(),
                            busy: false,
                            waiting: false,
                        });
                    host.sync(None, w, cx);
                });
                folders.hosts.push(host);
            }
            folders.activate("second".into(), Some(1), w, cx);
            assert_eq!(folders.active, 1);
        });
    });
    cx.run_until_parked();
    assert!(receivers[0].try_recv().is_err());
    assert!(matches!(receivers[1].try_recv(), Ok(Action::Preview(1))));
    cx.update(|w, cx| {
        folders.update(cx, |folders, cx| {
            folders.activate("first".into(), Some(1), w, cx);
            assert_eq!(folders.active, 0);
            assert_eq!(folders.hosts.len(), 2);
        });
    });
    cx.run_until_parked();
    assert!(matches!(receivers[0].try_recv(), Ok(Action::Preview(1))));
}
