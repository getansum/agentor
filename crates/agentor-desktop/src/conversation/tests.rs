use super::{Conversation, PAGE_ENTRIES, Row};
use agentor_desktop_model::fixtures::{Conversation as Script, result};
use agentor_protocol::{
    Question, QuestionId, QuestionOption, RecordSeq, SessionInstanceId, SessionPhase, SessionView,
    ToolResultRecord,
};
use gpui::{AppContext, TestAppContext};
use gpui_component::Root;
use serde_json::json;

fn idle(script: &Script) -> SessionView {
    script.view(SessionPhase::Idle)
}

#[gpui::test]
fn tool_details_toggle_on_click(cx: &mut TestAppContext) {
    use gpui::{Modifiers, MouseButton};
    cx.update(gpui_component::init);
    let view = cx.new(|cx| {
        let mut view = Conversation::default();
        let script = Script::default()
            .call("edit", "edit", json!({}))
            .outcome(ToolResultRecord {
                diff: Some(
                    "File: src/main.rs\n@@ -2,1 +2,1 @@\n-let old = 1;\n+let new = 2;".into(),
                ),
                ..result("edit", true, "{}")
            })
            .read("first", "src/main.rs")
            .read("second", "src/main.rs");
        view.sync(Some(1), Some(idle(&script)), false, cx);
        view
    });
    let column = cx.new(|_| TranscriptColumn(view.clone()));
    let (_, cx) = cx.add_window_view(|w, cx| Root::new(column, w, cx));
    cx.simulate_resize(gpui::size(gpui::px(640.), gpui::px(480.)));
    cx.run_until_parked();
    // Rows are named by the record that opened them.
    for expanded in [true, false] {
        let point = cx.debug_bounds("tool-toggle-1").unwrap().center();
        cx.simulate_mouse_down(point, MouseButton::Left, Modifiers::default());
        cx.simulate_mouse_up(point, MouseButton::Left, Modifiers::default());
        cx.run_until_parked();
        view.update(cx, |v, _| {
            assert_eq!(v.expanded.contains(&RecordSeq(1)), expanded);
        });
        let row = cx.debug_bounds("tool-row-1").unwrap();
        let header = cx.debug_bounds("tool-toggle-1").unwrap();
        assert_eq!(row.size.height > header.size.height, expanded);
    }
    cx.simulate_resize(gpui::size(gpui::px(340.), gpui::px(480.)));
    cx.run_until_parked();
    for selector in ["read-group-3", "tool-toggle-5", "read-group-3"] {
        let point = cx.debug_bounds(selector).unwrap().center();
        cx.simulate_mouse_down(point, MouseButton::Left, Modifiers::default());
        cx.simulate_mouse_up(point, MouseButton::Left, Modifiers::default());
        cx.run_until_parked();
        if selector == "tool-toggle-5" {
            view.update(cx, |v, _| assert!(v.expanded.contains(&RecordSeq(5))));
        }
    }
    view.update(cx, |v, _| {
        assert!(v.expanded.is_empty() && v.expanded_reads.is_empty())
    });
}

#[gpui::test]
fn report_links_open_their_destinations_on_click(cx: &mut TestAppContext) {
    use gpui::{Modifiers, MouseButton, point, px, size};

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let report = root.join("Кадр 1.png");
    std::fs::write(&report, []).unwrap();
    let source = concat!(
        "[Кадр](Кадр%201.png) · [Крупный план](https://example.com/close)\n\n",
        "## [Report][report]\n\n",
        "| [Table](https://example.com/table) |\n| --- |\n\n",
        "[report]: https://example.com/report\n",
    );
    cx.update(gpui_component::init);
    let view = cx.new(|cx| {
        let mut view = Conversation {
            media_root: Some(root),
            ..Default::default()
        };
        view.sync(
            Some(1),
            Some(idle(&Script::default().reply(source))),
            false,
            cx,
        );
        view
    });
    let column = cx.new(|_| TranscriptColumn(view));
    let (_, cx) = cx.add_window_view(|w, cx| Root::new(column, w, cx));
    cx.simulate_resize(size(px(640.), px(480.)));
    cx.run_until_parked();
    let expected = url::Url::from_file_path(&report).unwrap();
    for (selector, x, y, url) in [
        ("md-1-0", 12., 11., expected.as_str()),
        ("md-1-0", 72., 11., "https://example.com/close"),
        ("md-1-1", 12., 14., "https://example.com/report"),
        ("md-1-2", 19., 16., "https://example.com/table"),
    ] {
        let bounds = cx.debug_bounds(selector).unwrap();
        let click = bounds.origin + point(px(x), px(y));
        cx.simulate_mouse_down(click, MouseButton::Left, Modifiers::default());
        cx.simulate_mouse_up(click, MouseButton::Left, Modifiers::default());
        cx.run_until_parked();
        assert_eq!(cx.opened_url().as_deref(), Some(url), "{selector}");
    }
}

#[test]
fn lists_use_separate_paragraphs_without_rewriting_code() {
    let source = "До\n- **Tasks** — первая\n- **Agents** — вторая\n  - `Context`\n\n```sh\n- not a list\n```\n\n3. Первый\n4. Второй";
    let rendered = super::model::markdown(source);
    assert!(rendered.contains("До\n\n• **Tasks** — первая\n\n• **Agents** — вторая"));
    assert!(rendered.contains("\n\n\u{2003}• `Context`"));
    assert!(rendered.contains("```sh\n- not a list\n```"));
    assert!(rendered.ends_with("3\\. Первый\n\n4\\. Второй"));
}

/// A question asked while the model was writing.
fn asking() -> SessionView {
    Script::default()
        .turn()
        .user("Example?")
        .reply("```rust\nlet n = 1;\n```")
        .step()
        .writing("More...")
        .view(SessionPhase::WaitingForAnswer(Question {
            id: QuestionId(1),
            text: "Continue?".into(),
            multiple: false,
            options: vec![QuestionOption {
                id: "y".into(),
                label: "Yes".into(),
            }],
        }))
}

fn answered() -> Script {
    Script::default()
        .user("Example?")
        .reply("```rust\nlet n = 1;\n```")
}

#[gpui::test]
fn follows_late_layout_and_activity_unless_scrolled_up(cx: &mut TestAppContext) {
    use gpui::{ListOffset, px};
    cx.update(gpui_component::init);
    let view = cx.new(|_| Conversation::default());
    let mut script = (0..30).fold(Script::default(), |script, _| {
        script.reply("Длинная строка ".repeat(200))
    });
    view.update(cx, |v, cx| v.sync(Some(1), Some(idle(&script)), false, cx));
    let scroll = cx.update(|cx| view.read(cx).scroll.clone());
    let column = cx.new(|_| TranscriptColumn(view.clone()));
    let (_, cx) = cx.add_window_view(|w, cx| Root::new(column, w, cx));
    cx.simulate_resize(gpui::size(gpui::px(640.), gpui::px(300.)));
    cx.run_until_parked();
    assert_eq!(scroll.logical_scroll_top().item_ix, 30);
    // A narrower pane reflows the Markdown without a new snapshot.
    cx.simulate_resize(gpui::size(px(360.), px(300.)));
    cx.run_until_parked();
    assert_eq!(scroll.logical_scroll_top().item_ix, 30);
    script = script.user("Next");
    view.update(cx, |v, cx| v.sync(Some(1), Some(idle(&script)), false, cx));
    cx.run_until_parked();
    assert_eq!(scroll.logical_scroll_top().item_ix, 31);

    scroll.scroll_to(ListOffset {
        item_ix: 28,
        offset_in_item: px(120.),
    });
    script = script.reply("Done");
    view.update(cx, |v, cx| v.sync(Some(1), Some(idle(&script)), false, cx));
    cx.run_until_parked();
    let anchor = scroll.logical_scroll_top();
    assert_eq!(anchor.item_ix, 28);
    assert_eq!(anchor.offset_in_item, px(120.));

    view.update(cx, |v, cx| v.sync(Some(1), Some(idle(&script)), true, cx));
    cx.run_until_parked();
    assert_eq!(scroll.logical_scroll_top().item_ix, 32);

    view.update(cx, |v, cx| v.sync(Some(2), Some(idle(&script)), false, cx));
    cx.run_until_parked();
    assert_eq!(scroll.logical_scroll_top().item_ix, 32);
}

struct TranscriptColumn(gpui::Entity<Conversation>);

impl gpui::Render for TranscriptColumn {
    fn render(
        &mut self,
        _: &mut gpui::Window,
        _: &mut gpui::Context<Self>,
    ) -> impl gpui::IntoElement {
        use gpui::prelude::*;
        gpui::div()
            .size_full()
            .flex()
            .flex_col()
            .child(self.0.clone())
    }
}

#[gpui::test]
fn chat_images_open_originals(cx: &mut TestAppContext) {
    use agentor_runtime::media::MediaStore;
    use gpui::{Modifiers, MouseButton};

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let store = MediaStore::new(&root);
    let attachment = store.rgba(64, 48, vec![255; 64 * 48 * 4]).unwrap();
    let shown = store.rgba(100, 64, vec![220; 100 * 64 * 4]).unwrap();
    cx.update(|app| {
        gpui_component::init(app);
        app.set_global(super::images::OpenProbe(Default::default()));
    });
    let view = cx.new(|cx| {
        let mut view = Conversation {
            media_root: Some(root.clone()),
            ..Default::default()
        };
        let script = Script::default()
            .media("", vec![attachment.clone()])
            .call("image", "view_image", json!({}))
            .outcome(ToolResultRecord {
                images: vec![shown.clone()],
                ..result("image", true, "{}")
            });
        view.sync(Some(1), Some(idle(&script)), false, cx);
        view
    });
    let column = cx.new(|_| TranscriptColumn(view));
    let (_, cx) = cx.add_window_view(|w, cx| Root::new(column, w, cx));
    cx.simulate_resize(gpui::size(gpui::px(640.), gpui::px(480.)));
    cx.run_until_parked();
    for image in [&attachment, &shown] {
        let selector = format!("chat-image-{}", image.digest).leak();
        let point = cx.debug_bounds(selector).unwrap().center();
        cx.simulate_mouse_down(point, MouseButton::Left, Modifiers::default());
        cx.simulate_mouse_up(point, MouseButton::Left, Modifiers::default());
    }
    cx.run_until_parked();
    cx.update(|_, app| {
        let opened = app.global::<super::images::OpenProbe>().0.borrow();
        assert_eq!(opened.len(), 2);
        let bytes: Vec<_> = opened
            .iter()
            .map(|path| {
                assert_eq!(path.extension().unwrap(), "png");
                std::fs::read(path).unwrap()
            })
            .collect();
        for image in [attachment, shown] {
            assert!(bytes.contains(&store.load(&image).unwrap()));
        }
    });
}

#[gpui::test]
fn long_heading_and_table_reflow_with_the_column(cx: &mut TestAppContext) {
    cx.update(gpui_component::init);
    let view = cx.new(|_| Conversation::default());
    let heading =
        "## Важный момент — безопасное изменение настроек собственной среды после запуска\n\n";
    let table = "Момент | Пример\n---|---\nСо следующего пользовательского хода | Совместимое изменение представления контекста после запуска\n\n";
    let script = Script::default().reply(format!("{heading}{table}Продолжение"));
    view.update(cx, |v, cx| v.sync(Some(1), Some(idle(&script)), false, cx));
    let column = cx.new(|_| TranscriptColumn(view));
    let (_, cx) = cx.add_window_view(|w, cx| Root::new(column, w, cx));
    let mut wide = None;
    for width in [740., 360.] {
        cx.simulate_resize(gpui::size(gpui::px(width), gpui::px(900.)));
        cx.run_until_parked();
        let h = cx.debug_bounds("md-1-0").unwrap();
        let grid = cx.debug_bounds("md-1-1").unwrap();
        let tail = cx.debug_bounds("md-1-2").unwrap();
        assert!(h.bottom() < grid.top() && grid.bottom() < tail.top());
        if let Some((title, table)) = wide {
            assert!(
                h.size.height > title && grid.size.height > table,
                "{h:?} {grid:?}"
            );
        }
        wide = Some((h.size.height, grid.size.height));
    }
}

#[gpui::test]
fn prompts_align_right_and_do_not_overlap_replies(cx: &mut TestAppContext) {
    cx.update(gpui_component::init);
    let view = cx.new(|_| Conversation::default());
    let script = Script::default()
        .user("Да")
        .reply("Проверяю.")
        .user("Длинное сообщение с переносами. ".repeat(6));
    view.update(cx, |view, cx| {
        view.sync(Some(1), Some(idle(&script)), false, cx)
    });
    let column = cx.new(|_| TranscriptColumn(view));
    let (_, cx) = cx.add_window_view(|w, cx| Root::new(column, w, cx));
    for width in [720., 360.] {
        cx.simulate_resize(gpui::size(gpui::px(width), gpui::px(1000.)));
        cx.run_until_parked();
        let short = cx.debug_bounds("chat-block-1").unwrap();
        let reply = cx.debug_bounds("chat-block-2").unwrap();
        let long = cx.debug_bounds("chat-block-3").unwrap();
        assert!(short.bottom() < reply.top() && reply.bottom() < long.top());
        assert!(short.left() > reply.left() && long.left() > reply.left());
        assert_eq!(long.right(), reply.right());
        assert_eq!(short.right(), reply.right());
    }
}

#[gpui::test]
fn list_items_reserve_space_before_the_next_paragraph(cx: &mut TestAppContext) {
    cx.update(gpui_component::init);
    let view = cx.new(|_| Conversation::default());
    let paragraph = "Проверил ещё и Desktop. ".repeat(18);
    let replies = [
        "До\n\nПосле".to_owned(),
        format!(
            "До\n\n- {}\n- **Второй**\n- `третий`\n\nПосле",
            "длинный пункт ".repeat(24)
        ),
        format!("{paragraph}\n\n{paragraph}"),
        format!("- {paragraph}\n\n  {paragraph}"),
        format!("1. Коротко\n\n   {paragraph}\n\n   {paragraph}"),
        format!("> {paragraph}\n>\n> {paragraph}"),
        format!(
            "- **Tasks** — {paragraph}\n- **Agents** — {paragraph}\n- **Context** — {paragraph}"
        ),
        "Следующее сообщение".to_owned(),
    ];
    let script = replies.into_iter().fold(Script::default(), Script::reply);
    view.update(cx, |view, cx| {
        view.sync(Some(1), Some(idle(&script)), false, cx)
    });
    let column = cx.new(|_| TranscriptColumn(view.clone()));
    let (_, cx) = cx.add_window_view(|w, cx| Root::new(column, w, cx));
    let mut heights = Vec::new();
    for width in [660., 420., 660.] {
        // This geometry test needs all eight sample rows available for comparison.
        cx.simulate_resize(gpui::size(gpui::px(width), gpui::px(4000.)));
        view.update(cx, |view, cx| {
            view.scroll.scroll_to(gpui::ListOffset::default());
            cx.notify();
        });
        cx.run_until_parked();
        cx.update(|_, cx| {
            let scroll = &view.read(cx).scroll;
            // When everything fits, GPUI returns to its end sentinel. Query the
            // measured rows in top-relative coordinates without another layout.
            scroll.scroll_to(gpui::ListOffset::default());
            let height = |i| scroll.bounds_for_item(i).unwrap().size.height;
            for i in 3..=5 {
                assert!(
                    height(i) >= height(2) && height(i) < height(2) * 1.5,
                    "item {i}: {:?}, paragraphs {:?}",
                    height(i),
                    height(2)
                );
            }
            assert!(
                height(1) >= height(0) + gpui::px(132.),
                "{:?} vs {:?}",
                height(1),
                height(0)
            );
            assert!(height(6) >= height(2) + gpui::px(80.));
            heights.push(height(6));
        });
    }
    assert!(heights[1] > heights[0], "{heights:?}");
    assert_eq!(heights[0], heights[2]);
}

#[gpui::test]
fn renders_markdown_stream_and_question_in_isolation(cx: &mut TestAppContext) {
    cx.update(gpui_component::init);
    let view = cx.new(|_| Conversation::default());
    view.update(cx, |view, cx| view.sync(Some(1), Some(asking()), false, cx));
    let column = cx.new(|_| TranscriptColumn(view.clone()));
    let (_, cx) = cx.add_window_view(|window, cx| Root::new(column, window, cx));
    cx.simulate_resize(gpui::size(gpui::px(640.), gpui::px(900.)));
    cx.run_until_parked();
    cx.update(|_, cx| {
        let view = view.read(cx);
        assert_eq!(view.scroll.item_count(), 5);
        assert!(view.rendered_rows >= 5);
    });
}

#[gpui::test]
fn shows_recovery_only_for_the_focused_saved_session(cx: &mut TestAppContext) {
    cx.update(gpui_component::init);
    let view = cx.new(|_| Conversation::default());
    let mut data = idle(&answered());
    view.update(cx, |view, cx| {
        view.set_recovery(super::RecoveryNotice {
            interrupted_turns: 1,
            unknown_actions: 2,
        });
        view.set_error(Some("Connection failed".into()));
        view.sync(Some(1), Some(data.clone()), false, cx);
    });
    let column = cx.new(|_| TranscriptColumn(view.clone()));
    let (_, cx) = cx.add_window_view(|w, cx| Root::new(column, w, cx));
    cx.simulate_resize(gpui::size(gpui::px(640.), gpui::px(480.)));
    cx.run_until_parked();
    assert!(cx.debug_bounds("conversation-error").is_some());
    assert!(cx.debug_bounds("session-recovery").is_none());

    view.update(cx, |view, cx| {
        view.set_recovery(super::RecoveryNotice::default());
        view.set_error(None);
        data.state.instance_id = SessionInstanceId(2);
        view.sync(Some(2), Some(data), false, cx);
    });
    cx.run_until_parked();
    cx.update(|_, cx| {
        assert!(view.read(cx).recovery_summary().is_none());
        assert!(view.read(cx).current_error().is_none());
    });
}

#[gpui::test]
fn recovery_notice_emits_its_session_when_dismissed(cx: &mut TestAppContext) {
    use std::{cell::RefCell, rc::Rc};

    cx.update(gpui_component::init);
    let view = cx.new(|_| Conversation::default());
    let data = idle(&answered());
    view.update(cx, |view, cx| {
        view.set_recovery(super::RecoveryNotice {
            interrupted_turns: 1,
            unknown_actions: 0,
        });
        view.sync(Some(7), Some(data.clone()), false, cx);
    });
    let dismissed = Rc::new(RefCell::new(Vec::new()));
    let recorded = dismissed.clone();
    cx.update(|cx| {
        cx.subscribe(&view, move |_, event: &super::DismissRecovery, _| {
            recorded.borrow_mut().push(event.0);
        })
        .detach();
    });
    let column = cx.new(|_| TranscriptColumn(view.clone()));
    let (_, cx) = cx.add_window_view(|w, cx| Root::new(column, w, cx));
    cx.simulate_resize(gpui::size(gpui::px(640.), gpui::px(480.)));
    cx.run_until_parked();
    let dismiss = cx.debug_bounds("dismiss-recovery").expect("close button");
    cx.simulate_click(dismiss.center(), Default::default());
    cx.run_until_parked();
    assert_eq!(*dismissed.borrow(), [7]);
    // The notice stays until the worker confirms, like every other dispatched action.
    assert!(cx.debug_bounds("conversation-recovery").is_some());

    cx.update(|window, cx| {
        view.update(cx, |view, cx| {
            view.set_recovery(super::RecoveryNotice::default());
            view.sync(Some(7), Some(data), false, cx);
        });
        window.refresh();
    });
    cx.run_until_parked();
    // The rendered frame keeps stale debug selectors, so assert the cleared
    // model state instead of the element bounds.
    assert!(cx.update(|_, cx| view.read(cx).recovery_summary().is_none()));
}

#[gpui::test]
fn renders_only_a_window_of_a_long_transcript(cx: &mut TestAppContext) {
    cx.update(gpui_component::init);
    let view = cx.new(|_| Conversation::default());
    const COUNT: usize = 100_000;
    let script = (0..COUNT).fold(Script::default(), |script, i| {
        script.reply(format!("Message {i}\n\n```rust\nlet n = {i};\n```"))
    });
    view.update(cx, |v, cx| v.sync(Some(1), Some(idle(&script)), false, cx));
    let first = |v: &Conversation| match &v.vm.rows[0] {
        Row::Message(entry) => entry.seq,
        row => panic!("not a message: {row:?}"),
    };
    let nth = |index: usize| RecordSeq(index as u64 + 1);
    let column = cx.new(|_| TranscriptColumn(view.clone()));
    let (_, cx) = cx.add_window_view(|w, cx| Root::new(column, w, cx));
    cx.simulate_resize(gpui::size(gpui::px(640.), gpui::px(360.)));
    cx.run_until_parked();
    view.update(cx, |v, cx| {
        assert_eq!(v.scroll.item_count(), PAGE_ENTRIES);
        assert_eq!(v.scroll.logical_scroll_top().item_ix, PAGE_ENTRIES);
        assert_eq!(first(v), nth(COUNT - PAGE_ENTRIES));
        assert!((1..100).contains(&v.rendered_rows), "{}", v.rendered_rows);
        v.rendered_rows = 0;
        v.scroll.scroll_to(gpui::ListOffset {
            item_ix: 2,
            offset_in_item: gpui::px(12.),
        });
        cx.notify();
    });
    cx.run_until_parked();
    view.update(cx, |v, cx| {
        assert_eq!(v.scroll.logical_scroll_top().item_ix, 2);
        assert!((1..100).contains(&v.rendered_rows), "{}", v.rendered_rows);
        v.rendered_rows = 0;
        v.load_older(cx);
        let anchor = v.scroll.logical_scroll_top();
        assert_eq!(anchor.item_ix, PAGE_ENTRIES + 2);
        assert_eq!(anchor.offset_in_item, gpui::px(12.));
        v.scroll.scroll_to(gpui::ListOffset::default());
        cx.notify();
    });
    cx.run_until_parked();
    cx.update(|_, cx| {
        let v = view.read(cx);
        assert_eq!(v.scroll.logical_scroll_top().item_ix, 0);
        assert!(v.scroll.bounds_for_item(0).is_some());
        assert_eq!(first(v), nth(COUNT - 2 * PAGE_ENTRIES));
        assert!((1..100).contains(&v.rendered_rows), "{}", v.rendered_rows);
    });
}

#[gpui::test]
fn rewind_uses_the_opening_record_and_requires_confirmation(cx: &mut TestAppContext) {
    use std::{cell::RefCell, rc::Rc};
    cx.update(gpui_component::init);
    let view = cx.new(|_| Conversation::default());
    let script = Script::default()
        .turn()
        .step()
        .writing("Answ")
        .writing("er")
        .reply("Answer")
        .step()
        .writing("cut off")
        .end(agentor_protocol::TurnOutcome::Cancelled);
    view.update(cx, |v, cx| v.sync(Some(7), Some(idle(&script)), false, cx));
    let events = Rc::new(RefCell::new(Vec::new()));
    let seen = events.clone();
    cx.update(|cx| {
        cx.subscribe(&view, move |_, event: &super::Rewind, _| {
            seen.borrow_mut().push(event.clone());
        })
        .detach();
    });
    let column = cx.new(|_| TranscriptColumn(view.clone()));
    let (_, cx) = cx.add_window_view(|w, cx| Root::new(column, w, cx));
    cx.simulate_resize(gpui::size(gpui::px(640.), gpui::px(600.)));
    cx.run_until_parked();
    assert!(cx.debug_bounds("chat-block-7").is_some());
    assert!(cx.debug_bounds("rewind-through-7").is_none());
    assert!(cx.debug_bounds("rewind-edit-7").is_none());
    let edit = cx.debug_bounds("rewind-edit-3").unwrap().center();
    cx.simulate_click(edit, Default::default());
    cx.run_until_parked();
    assert!(events.borrow().is_empty());
    view.update(cx, |view, _| assert!(view.rewind_is_editing(RecordSeq(3))));
    let confirm = cx.debug_bounds("rewind-confirm").unwrap().center();
    cx.simulate_click(confirm, Default::default());
    cx.run_until_parked();
    assert_eq!(
        events.borrow_mut().pop(),
        Some(super::Rewind {
            session: 7,
            anchor: RecordSeq(3),
            kind: super::RewindKind::EditReply {
                text: "Answer".into()
            },
        })
    );
    view.update(cx, |view, cx| view.rewind_finished(true, cx));
    cx.run_until_parked();
    assert!(cx.debug_bounds("rewind-before-3").is_some());
    let through = cx.debug_bounds("rewind-through-3").unwrap().center();
    cx.simulate_click(through, Default::default());
    cx.run_until_parked();
    assert!(events.borrow().is_empty());
    assert!(cx.debug_bounds("rewind-warning").is_some());
    let cancel = cx.debug_bounds("rewind-cancel").unwrap().center();
    cx.simulate_click(cancel, Default::default());
    cx.run_until_parked();
    assert!(events.borrow().is_empty());
    view.update(cx, |view, _| assert!(view.rewind.is_none()));
    for selector in ["rewind-through-3", "rewind-confirm"] {
        let point = cx.debug_bounds(selector).expect(selector).center();
        cx.simulate_click(point, Default::default());
        cx.run_until_parked();
    }
    assert_eq!(
        *events.borrow(),
        [super::Rewind {
            session: 7,
            anchor: RecordSeq(3),
            kind: super::RewindKind::Through,
        }]
    );
}
