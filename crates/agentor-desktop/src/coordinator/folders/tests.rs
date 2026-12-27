use super::{Action, Coordinator, Folders, Layout};
use agentor_runtime::application::{EnvironmentRoot, environment_at};
use gpui::AppContext;

fn rooted_folders<'a>(
    cx: &'a mut gpui::TestAppContext,
    config: &std::path::Path,
) -> (gpui::Entity<Folders>, &'a mut gpui::VisualTestContext) {
    let mut folders = None;
    let (_, window) = cx.add_window_view(|w, cx| {
        let view = cx.new(|cx| Folders::empty(Some(config.to_owned()), w, cx));
        folders = Some(view.clone());
        gpui_component::Root::new(view, w, cx)
    });
    (folders.unwrap(), window)
}

fn report_session(
    host: &mut Coordinator,
    number: i64,
    id: &str,
    w: &mut gpui::Window,
    cx: &mut gpui::Context<Coordinator>,
) {
    use agentor_desktop_model::fixtures::Conversation;
    use agentor_protocol::SessionPhase;

    let mut view = Conversation::default().view(SessionPhase::Idle);
    view.state.session_id = Some(id.into());
    host.receive(
        super::State {
            current: Some(number),
            view: Some(view),
            ..Default::default()
        },
        w,
        cx,
    );
}

fn fake_connect(
    path: std::path::PathBuf,
    selection: super::LaunchSession,
    w: &mut gpui::Window,
    cx: &mut gpui::Context<Coordinator>,
) -> Coordinator {
    use super::LaunchSession::{New, Restore};

    let (number, id) = match selection {
        Restore { number, id } => (number, id),
        New(_) => (100, "new-session".into()),
        other => panic!("Unexpected launch: {other:?}"),
    };
    cx.spawn_in(w, async move |host, cx| {
        host.update_in(cx, |host, w, cx| report_session(host, number, &id, w, cx))
            .unwrap();
    })
    .detach();
    Coordinator::bind(path, Layout::default(), None, w, cx)
}

#[gpui::test]
fn startup_keeps_the_exact_saved_foreground_while_recovering_other_roots(
    cx: &mut gpui::TestAppContext,
) {
    use super::{Group, Registry, Startup, WorkspaceTrustDecision, projects::Focus};
    use agentor_desktop_model::contracts::Entry;

    cx.update(gpui_component::init);
    let temp = tempfile::tempdir().unwrap();
    let config = temp.path().join("config");
    let registry = Registry::open(&config).unwrap();
    let [foreground, hidden, undecided, untrusted, revoked] =
        ["foreground", "hidden", "undecided", "untrusted", "revoked"].map(|name| {
            let path = temp.path().join(name);
            std::fs::create_dir_all(path.join(".agentor")).unwrap();
            let path = super::projects::canonical_project(&path).unwrap();
            registry.register(&path).unwrap();
            path
        });
    for path in [&foreground, &hidden] {
        super::set_workspace_trust(
            path,
            &config.join("trust.sqlite3"),
            WorkspaceTrustDecision::Trusted,
        )
        .unwrap();
    }
    for path in [&untrusted, &revoked] {
        super::set_workspace_trust(
            path,
            &config.join("trust.sqlite3"),
            WorkspaceTrustDecision::Untrusted,
        )
        .unwrap();
    }
    let (folders, window) = rooted_folders(cx, &config);
    window.update(|w, cx| {
        folders.update(cx, |folders, cx| {
            folders.connect = fake_connect;
            let first =
                cx.new(|cx| Coordinator::bind(foreground.clone(), Layout::default(), None, w, cx));
            Folders::subscribe(&first, w, cx);
            folders.hosts.push(first.clone());
            folders.show(0, cx);
            report_session_in(&first, 7, "last-active", w, cx);
        });
    });
    window.run_until_parked();
    let focus = registry.focus().unwrap().unwrap();
    assert_eq!(
        focus,
        Focus {
            directory: foreground.clone(),
            number: 7,
            session_id: "last-active".into()
        }
    );

    // Exercise the same scan-result routing a new window uses on restart. The
    // foreground root also has a different recovery seed: Restore must use focus.
    let (folders, window) = rooted_folders(cx, &config);
    let roots = [&foreground, &hidden, &undecided, &untrusted, &revoked];
    window.update(|w, cx| {
        folders.update(cx, |folders, cx| {
            folders.connect = fake_connect;
            folders.apply_startup(
                Startup {
                    groups: roots
                        .into_iter()
                        .map(|directory| Group {
                            directory: directory.clone(),
                            label: String::new(),
                            entries: vec![Entry {
                                number: 7,
                                title: String::new(),
                                busy: false,
                                waiting: false,
                            }],
                        })
                        .collect(),
                    focus: registry.focus().unwrap(),
                    // The live trust check must reject a seed if trust changed after scanning.
                    recovery: [&foreground, &hidden, &revoked]
                        .into_iter()
                        .map(|directory| Focus {
                            directory: directory.clone(),
                            number: 2,
                            session_id: "interrupted".into(),
                        })
                        .collect(),
                },
                w,
                cx,
            );
        });
    });
    window.run_until_parked();
    assert!(!window.has_pending_prompt());
    window.update(|_, cx| {
        let folders = folders.read(cx);
        assert_eq!(folders.hosts.len(), 2);
        let active = folders.active_host().read(cx);
        assert_eq!(active.directory, foreground);
        assert_eq!(active.state.current, Some(7));
        assert_eq!(active.session_id.as_deref(), Some("last-active"));
        let hidden = folders.hosts[folders.host_index(&hidden, cx).unwrap()].read(cx);
        assert_eq!(hidden.state.current, Some(2));
        assert_eq!(hidden.session_id.as_deref(), Some("interrupted"));
    });
    assert_eq!(registry.focus().unwrap(), Some(focus));
}

fn report_session_in(
    host: &gpui::Entity<Coordinator>,
    number: i64,
    id: &str,
    w: &mut gpui::Window,
    cx: &mut gpui::App,
) {
    host.update(cx, |host, cx| report_session(host, number, id, w, cx));
}

#[gpui::test]
fn startup_scan_does_not_preempt_explicit_new_session(cx: &mut gpui::TestAppContext) {
    use super::{Startup, WorkspaceTrustDecision, projects::Focus};

    cx.update(gpui_component::init);
    let temp = tempfile::tempdir().unwrap();
    let config = temp.path().join("config");
    std::fs::create_dir(&config).unwrap();
    let [explicit, other] = ["explicit", "other"].map(|name| {
        let path = temp.path().join(name);
        std::fs::create_dir_all(path.join(".agentor")).unwrap();
        let path = super::projects::canonical_project(&path).unwrap();
        super::set_workspace_trust(
            &path,
            &config.join("trust.sqlite3"),
            WorkspaceTrustDecision::Trusted,
        )
        .unwrap();
        path
    });
    let (folders, window) = rooted_folders(cx, &config);
    window.update(|w, cx| {
        folders.update(cx, |folders, cx| {
            folders.connect = fake_connect;
            folders.restore_focus = false;
            folders.registry_write = true;
            folders.apply_startup(
                Startup {
                    groups: vec![],
                    focus: None,
                    recovery: [&explicit, &other]
                        .into_iter()
                        .map(|directory| Focus {
                            directory: directory.clone(),
                            number: 3,
                            session_id: "interrupted".into(),
                        })
                        .collect(),
                },
                w,
                cx,
            );
            assert!(folders.hosts.is_empty());
            folders.registry_write = false;
            folders.new_session(explicit.clone(), w, cx);
            folders.recover_hidden(w, cx);
        });
    });
    window.run_until_parked();
    window.update(|_, cx| {
        let folders = folders.read(cx);
        assert_eq!(folders.hosts.len(), 2);
        let active = folders.active_host().read(cx);
        assert_eq!(active.directory, explicit);
        assert_eq!(active.session_id.as_deref(), Some("new-session"));
        let other = folders.hosts[folders.host_index(&other, cx).unwrap()].read(cx);
        assert_eq!(other.session_id.as_deref(), Some("interrupted"));
    });
}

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
fn switching_projects_keeps_the_windows_sidebar_widths(cx: &mut gpui::TestAppContext) {
    use gpui::{px, size};

    cx.update(gpui_component::init);
    let (folders, window) = cx.add_window_view(|w, cx| Folders::empty(None, w, cx));
    window.simulate_resize(size(px(1400.), px(600.)));
    window.update(|w, cx| {
        folders.update(cx, |folders, cx| {
            for (name, left, right) in [("first", 245., 380.), ("second", 295., 290.)] {
                let layout = Layout {
                    left,
                    right,
                    ..Layout::default()
                };
                folders.hosts.push(cx.new(|cx| {
                    let mut host = Coordinator::bind(name.into(), layout, None, w, cx);
                    report_session(&mut host, 1, name, w, cx);
                    host
                }));
            }
        });
    });
    for index in [0, 1, 0] {
        window.update(|w, cx| {
            folders.update(cx, |folders, cx| folders.show(index, cx));
            w.refresh();
        });
        window.run_until_parked();
        let chat = window.debug_bounds("chat-column").unwrap();
        assert_eq!((chat.left(), chat.right()), (px(245.), px(1020.)));
    }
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
