use super::{Action, Coordinator, Folders, Layout};
use agentor_runtime::application::{EnvironmentRoot, environment_at};
use gpui::AppContext;

#[gpui::test]
fn first_folder_open_asks_for_trust_and_remembers_it(cx: &mut gpui::TestAppContext) {
    cx.update(gpui_component::init);
    let temp = tempfile::tempdir().unwrap();
    let config = temp.path().join("config");
    std::fs::create_dir_all(&config).unwrap();
    let folder = temp.path().join("project");
    std::fs::create_dir_all(folder.join(".agentor")).unwrap();
    let (folders, window) = cx.add_window_view(|w, cx| Folders::empty(Some(config.clone()), w, cx));
    window.update(|w, cx| {
        folders.update(cx, |folders, cx| folders.new_session(folder.clone(), w, cx));
    });
    window.run_until_parked();
    assert!(window.has_pending_prompt());
    window.update(|_, cx| assert!(folders.read(cx).hosts.is_empty()));
    window.simulate_prompt_answer("Trust");
    window.run_until_parked();
    let root = crate::projects::canonical_project(&folder).unwrap();
    let database = config.join("trust.sqlite3");
    window.run_until_parked();
    window.update(|_, cx| {
        assert!(matches!(
            agentor_runtime::application::workspace_trust(&root, &database),
            Ok(agentor_runtime::WorkspaceTrust::Trusted)
        ));
        assert!(
            folders
                .read(cx)
                .hosts
                .iter()
                .any(|host| host.read(cx).directory == root)
        );
    });
}

#[gpui::test]
fn declining_trust_records_the_refusal_and_skips_later_prompts(cx: &mut gpui::TestAppContext) {
    cx.update(gpui_component::init);
    let temp = tempfile::tempdir().unwrap();
    let config = temp.path().join("config");
    std::fs::create_dir_all(&config).unwrap();
    let folder = temp.path().join("project");
    std::fs::create_dir_all(folder.join(".agentor")).unwrap();
    let (folders, window) = cx.add_window_view(|w, cx| Folders::empty(Some(config.clone()), w, cx));
    window.update(|w, cx| {
        folders.update(cx, |folders, cx| folders.new_session(folder.clone(), w, cx));
    });
    window.run_until_parked();
    assert!(window.has_pending_prompt());
    window.simulate_prompt_answer("Don't Trust");
    window.run_until_parked();
    let root = crate::projects::canonical_project(&folder).unwrap();
    let database = config.join("trust.sqlite3");
    assert!(matches!(
        agentor_runtime::application::workspace_trust(&root, &database),
        Ok(agentor_runtime::WorkspaceTrust::Untrusted)
    ));
    window.update(|w, cx| {
        folders.update(cx, |folders, cx| folders.new_session(folder.clone(), w, cx));
    });
    window.run_until_parked();
    assert!(!window.has_pending_prompt());
    window.update(|_, cx| {
        assert!(
            folders
                .read(cx)
                .hosts
                .iter()
                .any(|host| host.read(cx).directory == root)
        );
    });
}

#[gpui::test]
fn selecting_session_focuses_its_message_input(cx: &mut gpui::TestAppContext) {
    use agentor_desktop_model::contracts::Entry;
    use gpui_component::Root;

    cx.update(gpui_component::init);
    let (tx, mut rx) = tokio::sync::mpsc::channel(2);
    let state = super::State {
        current: Some(1),
        entries: (1..=2)
            .map(|number| Entry {
                number,
                title: format!("Session {number}"),
                busy: false,
                waiting: false,
            })
            .collect(),
        ..Default::default()
    };
    let mut handles = None;
    let (_, cx) = cx.add_window_view(|w, cx| {
        let folders = cx.new(|cx| Folders::empty(None, w, cx));
        let host = cx.new(|cx| Coordinator::bind("first".into(), Layout::default(), tx, w, cx));
        folders.update(cx, |folders, cx| {
            Folders::subscribe(&host, w, cx);
            folders.hosts.push(host.clone());
            folders.show(0, cx);
        });
        host.update(cx, |host, cx| host.receive(state.clone(), w, cx));
        handles = Some(host);
        Root::new(folders, w, cx)
    });
    let host = handles.unwrap();
    cx.run_until_parked();
    let session = cx.debug_bounds("session-title-2").unwrap().center();
    cx.simulate_click(session, Default::default());
    assert!(matches!(rx.try_recv(), Ok(Action::Switch(2))));
    let state = super::State {
        ack: 1,
        current: Some(2),
        ..state
    };
    cx.update(|w, cx| host.update(cx, |host, cx| host.receive(state.clone(), w, cx)));
    cx.run_until_parked();
    cx.simulate_keystrokes("a enter");
    assert!(matches!(rx.try_recv(), Ok(Action::Send(text, _)) if text == "a"));

    cx.update(|w, cx| {
        host.update(cx, |host, cx| {
            host.receive(super::State { ack: 2, ..state }, w, cx)
        })
    });
    cx.run_until_parked();
    let session = cx.debug_bounds("session-title-2").unwrap().center();
    cx.simulate_click(session, Default::default());
    cx.run_until_parked();
    cx.simulate_keystrokes("b enter");
    assert!(matches!(rx.try_recv(), Ok(Action::Send(text, _)) if text == "b"));
}

#[gpui::test]
fn registered_folders_restore_without_opening_a_project(cx: &mut gpui::TestAppContext) {
    cx.update(gpui_component::init);
    let temp = tempfile::tempdir().unwrap();
    let config = temp.path().join("config");
    let root = super::projects::canonical_project(temp.path()).unwrap();
    let missing = root.join("offline");
    let environment = EnvironmentRoot::at(temp.path().join("environment"));
    {
        let registry = super::Registry::open(&config).unwrap();
        registry.register(&root).unwrap();
        registry.register(&root).unwrap();
        registry.register(&missing).unwrap();
    }
    let (folders, cx) = cx.add_window_view(|w, cx| {
        let mut folders = Folders::empty(Some(config.clone()), w, cx);
        folders.restore(config, move || environment_at(environment), w, cx);
        folders
    });
    cx.run_until_parked();
    cx.update(|_, cx| {
        let folders = folders.read(cx);
        assert!(folders.hosts.is_empty());
        assert!(folders.active.is_none());
        let host = folders.active_host().read(cx);
        assert!(host.state.current.is_none());
        assert_eq!(folders.saved.len(), 2);
        assert_eq!(folders.saved[0].directory, root);
        assert!(folders.saved[0].entries.is_empty());
        assert_eq!(folders.saved[1].directory, missing);
        assert!(folders.saved[1].label.contains("unavailable"));
    });
    assert!(!root.join(".agentor").exists());
}

#[gpui::test]
fn removing_a_folder_only_updates_the_desktop_registry(cx: &mut gpui::TestAppContext) {
    cx.update(gpui_component::init);
    let temp = tempfile::tempdir().unwrap();
    let config = temp.path().join("config");
    let root = temp.path().join("project");
    let offline = temp.path().join("offline");
    std::fs::create_dir_all(root.join(".agentor")).unwrap();
    let file = root.join("file.txt");
    let history = root.join(".agentor/history.sqlite3");
    std::fs::write(&file, b"project file").unwrap();
    std::fs::write(&history, b"history fixture").unwrap();

    let db = super::Registry::open(&config).unwrap();
    db.register(&root).unwrap();
    db.register(&offline).unwrap();
    let (folders, cx) = cx.add_window_view(|w, cx| Folders::empty(Some(config.clone()), w, cx));
    let (send, mut recv) = tokio::sync::mpsc::channel(8);
    cx.update(|w, cx| {
        folders.update(cx, |folders, cx| {
            folders.merge(
                [&root, &offline]
                    .into_iter()
                    .map(|path| super::Group {
                        directory: path.clone(),
                        label: path.display().to_string(),
                        entries: vec![],
                    })
                    .collect(),
                cx,
            );
            let host = cx.new(|cx| Coordinator::bind(root.clone(), Layout::default(), send, w, cx));
            Folders::subscribe(&host, w, cx);
            folders.hosts.push(host.clone());
            folders.active = Some(0);
            host.update(cx, |host, cx| {
                host.navigate(crate::sessions::Event::RemoveFolder(root.clone()), w, cx);
            });
        });
    });
    cx.run_until_parked();
    cx.update(|w, cx| {
        folders.update(cx, |folders, cx| {
            assert!(folders.hosts.is_empty());
            assert_eq!(folders.active_host(), &folders.empty);
            assert_eq!(folders.saved.len(), 1);
            assert_eq!(folders.saved[0].directory, offline);
            let empty = folders.empty.clone();
            empty.update(cx, |host, cx| {
                host.navigate(crate::sessions::Event::RemoveFolder(offline.clone()), w, cx);
            });
        });
    });
    assert!(matches!(
        recv.try_recv(),
        Err(tokio::sync::mpsc::error::TryRecvError::Disconnected)
    ));
    cx.run_until_parked();
    cx.update(|_, cx| assert!(folders.read(cx).saved.is_empty()));
    assert!(
        super::Registry::open(&config)
            .unwrap()
            .folders()
            .unwrap()
            .is_empty()
    );
    assert_eq!(std::fs::read(file).unwrap(), b"project file");
    assert_eq!(std::fs::read(history).unwrap(), b"history fixture");
}

#[gpui::test]
fn show_transfers_catalogue_scroll_between_folders(cx: &mut gpui::TestAppContext) {
    cx.update(gpui_component::init);
    let (folders, cx) = cx.add_window_view(|w, cx| Folders::empty(None, w, cx));
    cx.update(|w, cx| {
        folders.update(cx, |folders, cx| {
            for path in ["first", "second"] {
                let host =
                    cx.new(|cx| Coordinator::bind(path.into(), Layout::default(), None, w, cx));
                folders.hosts.push(host);
                folders.saved.push(super::Group {
                    directory: path.into(),
                    label: path.into(),
                    entries: (1..=20)
                        .map(|number| agentor_desktop_model::contracts::Entry {
                            number,
                            title: format!("Session {number}"),
                            busy: false,
                            waiting: false,
                        })
                        .collect(),
                });
            }
            folders.show(0, cx);
            let source = folders.hosts[0].read(cx).view.read(cx).sessions.clone();
            let target = folders.hosts[1].read(cx).view.read(cx).sessions.clone();
            source.read(cx).scroll_catalogue_to(gpui::ListOffset {
                item_ix: 3,
                offset_in_item: gpui::px(5.),
            });
            let before = source.read(cx).catalogue_offset();
            assert_ne!(target.read(cx).catalogue_offset().item_ix, before.item_ix);

            folders.show(1, cx);

            assert_eq!(folders.active_host(), &folders.hosts[1]);
            let after = target.read(cx).catalogue_offset();
            assert_eq!(after.item_ix, before.item_ix);
            assert_eq!(after.offset_in_item, before.offset_in_item);
        });
    });
}

#[gpui::test]
fn session_number_is_local_to_folder(cx: &mut gpui::TestAppContext) {
    cx.update(gpui_component::init);
    let (folders, cx) = cx.add_window_view(|w, cx| Folders::empty(None, w, cx));
    let mut receivers = vec![];
    cx.update(|w, cx| {
        folders.update(cx, |folders, cx| {
            assert!(folders.hosts.is_empty());
            assert!(folders.empty.read(cx).actions.is_none());
            assert!(folders.empty.read(cx).state.current.is_none());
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
            folders.open_saved("second".into(), 1, w, cx);
            assert_eq!(folders.active, Some(1));
        });
    });
    cx.run_until_parked();
    assert!(receivers[0].try_recv().is_err());
    assert!(matches!(receivers[1].try_recv(), Ok(Action::Switch(1))));
    cx.update(|w, cx| {
        folders.update(cx, |folders, cx| {
            folders.open_saved("first".into(), 1, w, cx);
            assert_eq!(folders.active, Some(0));
            assert_eq!(folders.hosts.len(), 2);
        });
    });
    cx.run_until_parked();
    assert!(matches!(receivers[0].try_recv(), Ok(Action::Switch(1))));
    cx.update(|w, cx| {
        folders.update(cx, |folders, cx| {
            let target = folders.hosts[1].clone();
            target.update(cx, |host, cx| {
                host.receive(
                    super::State {
                        ack: 1,
                        ..host.state.clone()
                    },
                    w,
                    cx,
                );
            });
            let source = folders.active_host().clone();
            Folders::subscribe(&source, w, cx);
            source.update(cx, |host, cx| {
                host.navigate(crate::sessions::Event::NewSession("second".into()), w, cx);
            });
        });
    });
    cx.run_until_parked();
    cx.update(|_, cx| assert_eq!(folders.read(cx).active, Some(1)));
    assert!(receivers[0].try_recv().is_err());
    assert!(matches!(receivers[1].try_recv(), Ok(Action::Create(title)) if title.is_empty()));
}
