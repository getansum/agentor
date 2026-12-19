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
    assert_eq!(vm.begin(Edit::Rename).as_deref(), Some("Title 1"));
    assert_eq!(vm.confirm(" \t"), None);
    assert_eq!(vm.confirm(" name "), Some(Event::Rename("name".into())));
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
    assert_eq!(vm.edit, Some(Edit::Rename));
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
