use super::{Edit, Entry, Event, Props, Sessions, ViewModel};
use gpui::{
    AppContext, Context, Entity, IntoElement, ParentElement, Render, Styled, TestAppContext,
    Window, div,
};
use gpui_component::Root;
use std::{cell::RefCell, rc::Rc};

fn fixture() -> Props {
    Props {
        directory: "example".into(),
        current: Some(1),
        tabs: vec![1, 2],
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
fn active_close_waits_for_success_and_failed_close_does_not_leak() {
    let mut vm = ViewModel::new(fixture());
    assert_eq!(vm.close(1), Some(Event::Switch(2)));
    vm.sync(
        Props {
            pending: true,
            ..fixture()
        },
        None,
    );
    assert_eq!(vm.props.tabs, [1, 2]);
    assert_eq!(vm.select(3), None);
    assert_eq!(vm.close(2), None);
    vm.sync(fixture(), Some(false));
    assert_eq!(vm.select(3), Some(Event::Switch(3)));
    vm.sync(
        Props {
            current: Some(3),
            ..fixture()
        },
        Some(true),
    );
    assert_eq!(vm.props.tabs, [1, 2, 3]);
    assert_eq!(vm.close(3), Some(Event::Switch(1)));
    vm.sync(fixture(), Some(true));
    assert_eq!(vm.props.tabs, [1, 2]);
}

#[test]
fn restore_prunes_unknown_tabs_and_last_tab_can_be_reopened() {
    let mut vm = ViewModel::new(Props {
        tabs: vec![2, 99],
        ..Props::default()
    });
    vm.sync(fixture(), None);
    assert_eq!(vm.props.tabs, [2, 1]);
    assert_eq!(vm.close(2), Some(Event::Changed));
    assert_eq!(vm.close(1), Some(Event::Changed));
    vm.sync(fixture(), None);
    assert!(vm.props.tabs.is_empty());
    assert_eq!(vm.select(1), Some(Event::Changed));
    assert_eq!(vm.props.tabs, [1]);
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
    assert_eq!(vm.begin(Edit::Create), None);
    vm.sync(fixture(), Some(false));
    assert_eq!(vm.edit, Some(target));
    assert_eq!(vm.begin(Edit::Create).as_deref(), Some(""));
    assert_eq!(vm.confirm("new"), Some(Event::Create("new".into())));
    vm.sync(fixture(), Some(true));
    assert_eq!(vm.edit, None);
    let mut props = fixture();
    props.entries.remove(0);
    props.current = Some(2);
    vm.sync(props, Some(true));
    assert!(!vm.props.tabs.contains(&1));
    assert!(vm.props.tabs.contains(&2));
}

struct Preview(Entity<Sessions>);
impl Render for Preview {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .size_full()
            .flex()
            .flex_col()
            .child(Sessions::tabs(&self.0, cx))
            .child(self.0.clone())
            .child(self.0.clone())
    }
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
fn inline_editor_emits_typed_create_on_enter(cx: &mut TestAppContext) {
    cx.update(gpui_component::init);
    let events = Rc::new(RefCell::new(Vec::new()));
    let mut editor = None;
    let (_, cx) = cx.add_window_view(|window, cx| {
        let view = cx.new(|cx| Sessions::new(fixture(), window, cx));
        let log = events.clone();
        cx.subscribe(&view, move |_, _, event: &Event, _| {
            log.borrow_mut().push(event.clone())
        })
        .detach();
        view.update(cx, |this, cx| this.begin(Edit::Create, window, cx));
        editor = Some(view.read(cx).name.clone());
        let preview = cx.new(|_| Preview(view));
        Root::new(preview, window, cx)
    });
    let input = editor.expect("window created");
    cx.update(|window, cx| input.update(cx, |input, cx| input.focus(window, cx)));
    cx.run_until_parked();
    cx.simulate_keystrokes("enter");
    assert_eq!(*events.borrow(), [Event::Changed]);
    cx.simulate_keystrokes("a b enter");
    assert_eq!(
        *events.borrow(),
        [Event::Changed, Event::Create("ab".into())]
    );
}

#[gpui::test]
fn catalogue_builds_only_visible_rows_including_the_last_folder(cx: &mut TestAppContext) {
    use agentor_desktop_model::sessions::Group;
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
        v.catalogue.scroll_to(ListOffset {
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
        [Event::Activate("second".into(), Some(COUNT as i64))]
    );
}

#[gpui::test]
fn tab_strip_builds_only_visible_tabs(cx: &mut TestAppContext) {
    use gpui::{Context, Entity, Render, ScrollStrategy, Window, div, prelude::*, px, size};

    struct TabStrip(Entity<Sessions>);
    impl Render for TabStrip {
        fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            div().size_full().child(Sessions::tabs(&self.0, cx))
        }
    }

    const COUNT: i64 = 10_000;
    cx.update(gpui_component::init);
    let mut sessions = None;
    let (_, window) = cx.add_window_view(|w, cx| {
        let mut props = fixture();
        props.entries = (1..=COUNT)
            .map(|number| Entry {
                number,
                title: format!("Session {number}"),
                busy: false,
                waiting: false,
            })
            .collect();
        props.tabs = (1..=COUNT).collect();
        let view = cx.new(|cx| Sessions::new(props, w, cx));
        sessions = Some(view.clone());
        let strip = cx.new(|_| TabStrip(view));
        Root::new(strip, w, cx)
    });
    let view = sessions.unwrap();
    window.simulate_resize(size(px(640.), px(300.)));
    window.run_until_parked();
    view.update(window, |v, cx| {
        assert_eq!(v.open_tabs().len(), COUNT as usize);
        assert!((1..100).contains(&v.rendered_tabs.replace(0)));
        v.tab_scroll
            .scroll_to_item(COUNT as usize - 1, ScrollStrategy::Top);
        cx.notify();
    });
    window.run_until_parked();
    window.update(|_, cx| {
        let v = view.read(cx);
        assert!((1..100).contains(&v.rendered_tabs.get()));
        assert!(v.tab_scroll.base_handle().offset().x < px(-2_000_000.));
    });
}
