use super::{Edit, Entry, Event, Props, Sessions, ViewModel};
use agentor_desktop_model::sessions::Group;
use gpui::{AppContext, TestAppContext};
use gpui_component::Root;
use std::{cell::RefCell, rc::Rc};

fn fixture() -> Props {
    Props {
        directory: "example".into(),
        current: Some(1),
        entries: (1..=3)
            .map(|number| Entry {
                number,
                title: format!("Title {number}"),
                busy: false,
                waiting: false,
            })
            .collect(),
        ..Props::default()
    }
}

#[test]
fn selection_follows_snapshots_and_reselecting_shows_main_chat() {
    let mut vm = ViewModel::new(fixture());
    assert_eq!(vm.select(1), Some(Event::ShowMain));
    assert_eq!(vm.select(2), Some(Event::Switch(2)));
    vm.sync(
        Props {
            pending: true,
            ..fixture()
        },
        None,
    );
    assert_eq!(vm.props.current, Some(1));
    assert_eq!(vm.select(3), None);
    vm.sync(fixture(), Some(false));
    assert_eq!(vm.select(3), Some(Event::Switch(3)));
    vm.sync(
        Props {
            current: Some(3),
            ..fixture()
        },
        Some(true),
    );
    assert_eq!(vm.select(3), Some(Event::ShowMain));
    assert_eq!(vm.select(99), None);
}

#[test]
fn edits_validate_and_survive_failed_ack() {
    let mut vm = ViewModel::new(fixture());
    let target = Edit::Rename("example".into(), 2);
    assert_eq!(vm.begin(target.clone()).as_deref(), Some("Title 2"));
    assert_eq!(vm.confirm(" \t"), None);
    assert_eq!(
        vm.confirm(" name "),
        Some(Event::Rename("example".into(), 2, "name".into()))
    );
    vm.sync(
        Props {
            pending: true,
            ..fixture()
        },
        None,
    );
    assert_eq!(vm.confirm("duplicate"), None);
    assert_eq!(vm.begin(target.clone()), None);
    vm.sync(fixture(), Some(false));
    assert_eq!(vm.edit, Some(target));
    assert_eq!(
        vm.confirm("new"),
        Some(Event::Rename("example".into(), 2, "new".into()))
    );
    vm.sync(fixture(), Some(true));
    assert_eq!(vm.edit, None);
    let mut props = fixture();
    props.entries.remove(0);
    props.current = Some(2);
    vm.sync(props, Some(true));
    assert_eq!(vm.select(1), None);
    assert_eq!(vm.select(2), Some(Event::ShowMain));
}

#[gpui::test]
fn deletion_requires_explicit_modal_confirmation(cx: &mut TestAppContext) {
    cx.update(gpui_component::init);
    let events = Rc::new(RefCell::new(Vec::new()));
    let mut sessions = None;
    let (_, window) = cx.add_window_view(|w, cx| {
        let view = cx.new(|cx| Sessions::new(fixture(), w, cx));
        let log = events.clone();
        cx.subscribe(&view, move |_, _, event: &Event, _| {
            log.borrow_mut().push(event.clone())
        })
        .detach();
        sessions = Some(view.clone());
        Root::new(view, w, cx)
    });
    let view = sessions.unwrap();
    for answer in ["Cancel", "Delete"] {
        window.update(|w, cx| {
            view.update(cx, |this, cx| {
                this.confirm_delete("example".into(), 1, "Title 1", w, cx);
                assert!(!this.editing());
            })
        });
        window.run_until_parked();
        assert!(window.has_pending_prompt());
        assert!(events.borrow().is_empty());
        window.simulate_prompt_answer(answer);
        window.run_until_parked();
    }
    assert_eq!(*events.borrow(), [Event::Delete("example".into(), 1)]);
}

#[gpui::test]
fn remove_folder_button_appears_on_hover_and_confirms_without_opening_the_folder(
    cx: &mut TestAppContext,
) {
    use gpui::{Modifiers, MouseButton, point, px, size};

    cx.update(gpui_component::init);
    let events = Rc::new(RefCell::new(Vec::new()));
    let mut sessions = None;
    let (_, window) = cx.add_window_view(|w, cx| {
        let view = cx.new(|cx| {
            Sessions::new(
                Props {
                    groups: vec![agentor_desktop_model::sessions::Group {
                        directory: "offline".into(),
                        label: "offline · unavailable".into(),
                        entries: vec![],
                    }],
                    ..Props::default()
                },
                w,
                cx,
            )
        });
        let log = events.clone();
        cx.subscribe(&view, move |_, _, event: &Event, _| {
            log.borrow_mut().push(event.clone())
        })
        .detach();
        sessions = Some(view.clone());
        Root::new(view, w, cx)
    });
    let view = sessions.unwrap();
    window.simulate_resize(size(px(300.), px(440.)));
    window.run_until_parked();
    assert!(window.debug_bounds("remove-folder").is_none());
    for answer in ["Cancel", "Remove"] {
        let hover = window.update(|_, cx| {
            let heading = view.read(cx).catalogue.bounds_for_item(0).unwrap();
            point(heading.left() + px(40.), heading.center().y)
        });
        window.simulate_mouse_move(hover, None, Modifiers::default());
        window.run_until_parked();
        let click = window.debug_bounds("remove-folder").unwrap().center();
        window.simulate_mouse_move(click, None, Modifiers::default());
        window.run_until_parked();
        window.simulate_mouse_down(click, MouseButton::Left, Modifiers::default());
        window.simulate_mouse_up(click, MouseButton::Left, Modifiers::default());
        window.run_until_parked();
        assert!(window.has_pending_prompt());
        assert!(events.borrow().is_empty());
        window.simulate_prompt_answer(answer);
        window.run_until_parked();
    }
    assert_eq!(*events.borrow(), [Event::RemoveFolder("offline".into())]);
}

#[gpui::test]
fn projects_header_buttons_pick_folder_and_create_session_in_current_project(
    cx: &mut TestAppContext,
) {
    use gpui::{Modifiers, MouseButton, px, size};

    cx.update(gpui_component::init);
    let events = Rc::new(RefCell::new(Vec::new()));
    let mut sessions = None;
    let (_, window) = cx.add_window_view(|w, cx| {
        let view = cx.new(|cx| Sessions::new(fixture(), w, cx));
        let log = events.clone();
        cx.subscribe(&view, move |_, _, event: &Event, _| {
            log.borrow_mut().push(event.clone())
        })
        .detach();
        sessions = Some(view.clone());
        Root::new(view, w, cx)
    });
    let view = sessions.unwrap();
    window.simulate_resize(size(px(300.), px(440.)));
    window.run_until_parked();
    for selector in ["add-project-folder", "new-project-session"] {
        let target = window.debug_bounds(selector).unwrap().center();
        let mods = Modifiers::default();
        window.simulate_mouse_move(target, None, mods);
        window.simulate_mouse_down(target, MouseButton::Left, mods);
        window.simulate_mouse_up(target, MouseButton::Left, mods);
        window.run_until_parked();
    }
    assert_eq!(
        *events.borrow(),
        [Event::PickFolder, Event::NewSession("example".into())]
    );
    window.update(|_, cx| {
        view.update(cx, |view, cx| {
            view.sync(
                Props {
                    directory: "other".into(),
                    ..fixture()
                },
                None,
                cx,
            )
        });
    });
    window.run_until_parked();
    let target = window.debug_bounds("new-project-session").unwrap().center();
    let mods = Modifiers::default();
    window.simulate_mouse_move(target, None, mods);
    window.simulate_mouse_down(target, MouseButton::Left, mods);
    window.simulate_mouse_up(target, MouseButton::Left, mods);
    window.run_until_parked();
    assert_eq!(
        events.borrow().last(),
        Some(&Event::NewSession("other".into()))
    );
}

#[gpui::test]
fn folder_heading_and_hover_plus_open_new_sessions_without_editing(cx: &mut TestAppContext) {
    use gpui::{Modifiers, MouseButton, px, size};

    cx.update(gpui_component::init);
    let events = Rc::new(RefCell::new(Vec::new()));
    let mut sessions = None;
    let (_, window) = cx.add_window_view(|w, cx| {
        let mut props = fixture();
        props.groups.push(Group {
            directory: props.directory.clone(),
            label: "Example".into(),
            entries: vec![],
        });
        let view = cx.new(|cx| Sessions::new(props, w, cx));
        let log = events.clone();
        cx.subscribe(&view, move |_, _, event: &Event, _| {
            log.borrow_mut().push(event.clone())
        })
        .detach();
        sessions = Some(view.clone());
        Root::new(view, w, cx)
    });
    let view = sessions.unwrap();
    window.simulate_resize(size(px(300.), px(440.)));
    window.run_until_parked();
    assert!(window.debug_bounds("new-folder-session").is_none());

    let heading = window.debug_bounds("open-folder").unwrap().center();
    let mods = Modifiers::default();
    window.simulate_mouse_move(heading, None, mods);
    window.run_until_parked();
    let plus = window.debug_bounds("new-folder-session").unwrap().center();
    assert!(window.debug_bounds("remove-folder").is_some());
    let expected = Event::NewSession("example".into());
    for (index, target) in [plus, heading].into_iter().enumerate() {
        window.simulate_mouse_move(target, None, mods);
        window.simulate_mouse_down(target, MouseButton::Left, mods);
        window.simulate_mouse_up(target, MouseButton::Left, mods);
        window.run_until_parked();
        window.update(|_, cx| assert!(!view.read(cx).editing()));
        assert_eq!(*events.borrow(), vec![expected.clone(); index + 1]);
    }
    window.simulate_keystrokes("enter");
    window.run_until_parked();
    window.update(|_, cx| assert!(!view.read(cx).editing()));
    assert_eq!(*events.borrow(), vec![expected; 3]);
}

#[test]
fn catalogue_keeps_saved_sessions_until_live_snapshot_arrives() {
    let live = fixture();
    let group = Group {
        directory: live.directory.clone(),
        label: "Example".into(),
        entries: vec![live.entries[1].clone()],
    };
    let loading = Props {
        directory: group.directory.clone(),
        ..Default::default()
    };
    let inactive = Props::default();
    assert_eq!(
        inactive.catalogue_entries(&group),
        loading.catalogue_entries(&group)
    );
    assert_eq!(loading.catalogue_entries(&group), group.entries);
    assert_eq!(live.catalogue_entries(&group), live.entries);
}

#[gpui::test]
fn session_title_only_reserves_action_space_while_hovered(cx: &mut TestAppContext) {
    use gpui::{Modifiers, point, px, size};

    cx.update(gpui_component::init);
    let (_, window) = cx.add_window_view(|w, cx| {
        let view = cx.new(|cx| {
            let mut props = fixture();
            props.entries[0].busy = true;
            props.entries[0].title = "Длинное название работающей сессии".repeat(3);
            props.groups = vec![agentor_desktop_model::sessions::Group {
                directory: props.directory.clone(),
                label: "Example".into(),
                entries: vec![],
            }];
            Sessions::new(props, w, cx)
        });
        Root::new(view, w, cx)
    });
    window.simulate_resize(size(px(300.), px(440.)));
    window.run_until_parked();
    let edge = window.debug_bounds("activity-at-edge").unwrap();
    let idle_title = window.debug_bounds("session-title-1").unwrap();
    assert!(window.debug_bounds("activity-with-actions").is_none());
    assert!(window.debug_bounds("session-actions").is_none());
    assert!(edge.left() - idle_title.right() < px(10.));

    window.simulate_mouse_move(
        point(edge.left() - px(80.), edge.center().y),
        None,
        Modifiers::default(),
    );
    window.run_until_parked();
    let hovered = window.debug_bounds("activity-with-actions").unwrap();
    // GPUI retains debug bounds from previous frames; compare the painted positions.
    let actions = window.debug_bounds("session-actions").unwrap();
    assert_eq!(edge.right(), actions.right());
    assert!(hovered.right() < actions.left());
    let hover_title = window.debug_bounds("session-title-1").unwrap();
    assert!(hover_title.right() <= hovered.left());
    assert!(idle_title.size.width - hover_title.size.width >= actions.size.width);

    window.simulate_mouse_move(point(edge.center().x, px(420.)), None, Modifiers::default());
    window.run_until_parked();
    assert_eq!(window.debug_bounds("session-title-1"), Some(idle_title));
}

#[gpui::test]
fn inline_editor_emits_typed_rename_on_enter(cx: &mut TestAppContext) {
    cx.update(gpui_component::init);
    let events = Rc::new(RefCell::new(Vec::new()));
    let mut editor = None;
    let (_, cx) = cx.add_window_view(|window, cx| {
        let mut props = fixture();
        props.groups.push(Group {
            directory: props.directory.clone(),
            label: "Example".into(),
            entries: vec![],
        });
        let view = cx.new(|cx| Sessions::new(props, window, cx));
        let log = events.clone();
        cx.subscribe(&view, move |_, _, event: &Event, _| {
            log.borrow_mut().push(event.clone())
        })
        .detach();
        view.update(cx, |this, cx| {
            this.begin(Edit::Rename("example".into(), 2), window, cx);
        });
        editor = Some(view.read(cx).name.clone());
        Root::new(view, window, cx)
    });
    let input = editor.expect("window created");
    cx.update(|window, cx| {
        input.update(cx, |input, cx| {
            input.set_value("", window, cx);
            input.focus(window, cx);
        });
    });
    cx.run_until_parked();
    cx.simulate_keystrokes("enter");
    assert_eq!(*events.borrow(), [Event::Changed]);
    cx.simulate_keystrokes("a b enter");
    assert_eq!(
        *events.borrow(),
        [
            Event::Changed,
            Event::Rename("example".into(), 2, "ab".into())
        ]
    );
}

#[gpui::test]
fn catalogue_builds_only_visible_rows_including_the_last_folder(cx: &mut TestAppContext) {
    use gpui::{ListOffset, MouseButton, point, px, size};

    const COUNT: usize = 10_000;
    cx.update(gpui_component::init);
    let events = Rc::new(RefCell::new(Vec::new()));
    let mut sessions = None;
    let (_, window) = cx.add_window_view(|w, cx| {
        let mut props = fixture();
        props.groups = vec![
            Group {
                directory: props.directory.clone(),
                label: "Example".into(),
                entries: vec![],
            },
            Group {
                directory: "second".into(),
                label: "Second".into(),
                entries: (1..=COUNT)
                    .map(|i| Entry {
                        number: i as i64,
                        title: format!("Session {i}"),
                        busy: false,
                        waiting: false,
                    })
                    .collect(),
            },
        ];
        let view = cx.new(|cx| Sessions::new(props, w, cx));
        let log = events.clone();
        cx.subscribe(&view, move |_, _, event: &Event, _| {
            log.borrow_mut().push(event.clone())
        })
        .detach();
        sessions = Some(view.clone());
        Root::new(view, w, cx)
    });
    let view = sessions.unwrap();
    window.simulate_resize(size(px(300.), px(440.)));
    window.run_until_parked();
    view.update(window, |v, cx| {
        assert_eq!(v.catalogue.item_count(), COUNT + 5);
        assert!((1..100).contains(&v.rendered_rows), "{}", v.rendered_rows);
        v.rendered_rows = 0;
        v.scroll_catalogue_to(ListOffset {
            item_ix: COUNT,
            offset_in_item: px(0.),
        });
        cx.notify();
    });
    window.run_until_parked();
    let click = window.update(|_, cx| {
        let v = view.read(cx);
        assert!((1..100).contains(&v.rendered_rows), "{}", v.rendered_rows);
        let last = v
            .catalogue
            .bounds_for_item(COUNT + 4)
            .expect("last session is reachable");
        point(last.left() + px(55.), last.top() + px(12.))
    });
    window.simulate_mouse_down(click, MouseButton::Left, gpui::Modifiers::default());
    window.simulate_mouse_up(click, MouseButton::Left, gpui::Modifiers::default());
    assert_eq!(
        *events.borrow(),
        [Event::OpenSaved("second".into(), COUNT as i64)]
    );
}

#[gpui::test]
fn tab_strip_builds_only_visible_tabs(cx: &mut TestAppContext) {
    use gpui::{Context, Entity, Render, ScrollStrategy, Window, div, prelude::*, px, size};

    struct TabStrip(Entity<Sessions>);
    impl Render for TabStrip {
        fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            div().size_full().child(Sessions::agent_tabs(
                &self.0,
                cx,
                COUNT as usize,
                None,
                |i, _| div().child(i.to_string()).into_any_element(),
            ))
        }
    }

    const COUNT: i64 = 10_000;
    cx.update(gpui_component::init);
    let mut sessions = None;
    let (_, window) = cx.add_window_view(|w, cx| {
        let props = fixture();
        let view = cx.new(|cx| Sessions::new(props, w, cx));
        sessions = Some(view.clone());
        let strip = cx.new(|_| TabStrip(view));
        Root::new(strip, w, cx)
    });
    let view = sessions.unwrap();
    window.simulate_resize(size(px(640.), px(300.)));
    window.run_until_parked();
    view.update(window, |v, cx| {
        assert!((1..100).contains(&v.rendered_tabs.replace(0)));
        v.tab_scroll
            .scroll_to_item(COUNT as usize - 1, ScrollStrategy::Top);
        cx.notify();
    });
    window.run_until_parked();
    window.update(|_, cx| {
        let v = view.read(cx);
        assert!((1..100).contains(&v.rendered_tabs.get()));
        assert!(v.tab_scroll.base_handle().offset().x < px(-1_570_000.));
    });
}
