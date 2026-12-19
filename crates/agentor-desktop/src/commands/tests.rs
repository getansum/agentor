use super::{Command, Entry, Palette, RESULT_HEIGHT, RESULTS_MAX_HEIGHT, init};
use gpui::{
    AppContext, Entity, Modifiers, MouseButton, TestAppContext, VisualTestContext, point, px, size,
};
use gpui_component::Root;
use std::{cell::RefCell, rc::Rc};

const SESSION_COUNT: i64 = 10_000;

type EventLog = Rc<RefCell<Vec<Option<Command>>>>;

fn open_palette(cx: &mut TestAppContext) -> (Entity<Palette>, &mut VisualTestContext, EventLog) {
    cx.update(gpui_component::init);
    cx.update(init);
    let events = Rc::new(RefCell::new(Vec::new()));
    let mut palette = None;
    let (_, window) = cx.add_window_view(|w, cx| {
        let entries = (1..=SESSION_COUNT)
            .map(|number| Entry {
                number,
                title: format!("Fixture {number}"),
                busy: false,
                waiting: false,
            })
            .collect();
        let view = cx.new(|cx| Palette::new(entries, w, cx));
        let log = events.clone();
        cx.subscribe(&view, move |_, _, command: &Option<Command>, _| {
            log.borrow_mut().push(*command);
        })
        .detach();
        palette = Some(view.clone());
        Root::new(view, w, cx)
    });
    let palette = palette.unwrap();
    window.simulate_resize(size(px(520.), px(440.)));
    window.update(|w, cx| palette.update(cx, |picker, cx| picker.focus(w, cx)));
    window.run_until_parked();
    (palette, window, events)
}

#[gpui::test]
fn long_palette_builds_a_viewport_and_reaches_the_last_result(cx: &mut TestAppContext) {
    let (palette, window, events) = open_palette(cx);
    palette.update(window, |picker, _| {
        assert_eq!(picker.results.len(), SESSION_COUNT as usize + 5);
        assert!(
            (1..80).contains(&picker.rendered_rows),
            "{}",
            picker.rendered_rows
        );
        picker.rendered_rows = 0;
    });

    window.simulate_keystrokes("up");
    window.run_until_parked();
    let click = window.update(|_, cx| {
        let picker = palette.read(cx);
        let last = picker.results.len() - 1;
        assert_eq!(picker.selected, last);
        assert!(
            (1..40).contains(&picker.rendered_rows),
            "{}",
            picker.rendered_rows
        );
        let scroll = picker.scroll.0.borrow();
        let bounds = scroll.base_handle.bounds();
        assert_eq!(bounds.size.height, px(RESULTS_MAX_HEIGHT));
        let row_top = bounds.top() + scroll.base_handle.offset().y + px(RESULT_HEIGHT) * last;
        assert!(row_top >= bounds.top());
        assert!(row_top + px(RESULT_HEIGHT) <= bounds.bottom());
        point(bounds.left() + px(20.), row_top + px(RESULT_HEIGHT / 2.))
    });
    window.simulate_mouse_down(click, MouseButton::Left, Modifiers::default());
    window.simulate_mouse_up(click, MouseButton::Left, Modifiers::default());
    window.simulate_keystrokes("enter down enter escape");
    assert_eq!(
        *events.borrow(),
        [
            Some(Command::Session(SESSION_COUNT)),
            Some(Command::Session(SESSION_COUNT)),
            Some(Command::Project),
            None,
        ]
    );
}

#[gpui::test]
fn queries_reset_the_viewport_and_empty_results_do_not_run_commands(cx: &mut TestAppContext) {
    let (palette, window, events) = open_palette(cx);
    window.simulate_keystrokes("up");
    window.run_until_parked();
    window.update(|_, cx| {
        assert!(palette.read(cx).scroll.0.borrow().base_handle.offset().y < px(0.));
    });

    let set_query = |window: &mut VisualTestContext, query: &'static str| {
        window.update(|w, cx| {
            let input = palette.read(cx).input.clone();
            input.update(cx, |input, cx| input.set_value(query, w, cx));
        });
        window.run_until_parked();
    };
    set_query(window, "fixture");
    window.update(|_, cx| {
        let picker = palette.read(cx);
        assert_eq!(picker.results.len(), SESSION_COUNT as usize);
        assert_eq!(picker.selected, 0);
        assert_eq!(picker.scroll.0.borrow().base_handle.offset().y, px(0.));
    });
    window.simulate_keystrokes("enter");
    assert_eq!(*events.borrow(), [Some(Command::Session(1))]);

    palette.update(window, |picker, _| picker.rendered_rows = 0);
    set_query(window, "does not match");
    window.simulate_keystrokes("up down enter");
    window.update(|_, cx| {
        let picker = palette.read(cx);
        assert!(picker.results.is_empty());
        assert_eq!(picker.rendered_rows, 0);
    });
    assert_eq!(*events.borrow(), [Some(Command::Session(1))]);

    set_query(window, "open settings");
    window.update(|_, cx| {
        let picker = palette.read(cx);
        assert_eq!(picker.selected, 0);
        assert_eq!(
            picker.scroll.0.borrow().base_handle.bounds().size.height,
            px(RESULT_HEIGHT)
        );
    });
    window.simulate_keystrokes("enter");
    assert_eq!(
        *events.borrow(),
        [Some(Command::Session(1)), Some(Command::Settings)]
    );
}
