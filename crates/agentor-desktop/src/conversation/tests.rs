use super::{Conversation, Role, Row, ViewModel};
use agentor_protocol::{
    DialogueMessage, Question, QuestionId, QuestionOption, SessionInstanceId, SessionPhase,
    SessionSnapshot,
};
use gpui::{AppContext, TestAppContext};
use gpui_component::Root;
use std::sync::Arc;

#[gpui::test]
fn tool_details_toggle_on_click(cx: &mut TestAppContext) {
    use agentor_desktop_model::activity::{Activity, Cursor};
    use agentor_protocol::Progress;
    use gpui::{Modifiers, MouseButton};
    cx.update(gpui_component::init);
    let view = cx.new(|cx| {
        let mut view = Conversation::default();
        let mut activity = Activity::default();
        let mut cursor = Cursor::default();
        for event in [
            Progress::ToolStarted {
                id: "edit",
                name: "edit",
                arguments_json: "{}",
            },
            Progress::ToolDetail {
                id: "edit",
                result: "{}",
                diff: Some("File: src/main.rs\n@@ -2,1 +2,1 @@\n-let old = 1;\n+let new = 2;"),
            },
        ] {
            cursor.record_at(&mut activity, event, 0, crate::activity::label);
        }
        for id in ["first", "second"] {
            for event in [
                Progress::ToolStarted {
                    id,
                    name: "read",
                    arguments_json: r#"{"path":"src/main.rs"}"#,
                },
                Progress::ToolDetail {
                    id,
                    result: r#"{"lines":[{"number":3,"text":"fn main() {}"}]}"#,
                    diff: None,
                },
                Progress::ToolFinished {
                    id,
                    name: "read",
                    ok: true,
                },
            ] {
                cursor.record_at(&mut activity, event, 0, crate::activity::label);
            }
        }
        let mut data = snapshot();
        data.messages = vec![DialogueMessage::User("Edit a file".into())].into();
        data.phase = SessionPhase::Idle;
        data.partial_answer.clear();
        view.activity(activity);
        view.sync(Some(1), Some(data), false, cx);
        view
    });
    struct Column(gpui::Entity<Conversation>);
    impl gpui::Render for Column {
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
    let column = cx.new(|_| Column(view.clone()));
    let (_, cx) = cx.add_window_view(|w, cx| Root::new(column, w, cx));
    cx.simulate_resize(gpui::size(gpui::px(640.), gpui::px(480.)));
    cx.run_until_parked();
    for expanded in [true, false] {
        let point = cx.debug_bounds("tool-toggle-0").unwrap().center();
        cx.simulate_mouse_down(point, MouseButton::Left, Modifiers::default());
        cx.simulate_mouse_up(point, MouseButton::Left, Modifiers::default());
        cx.run_until_parked();
        view.update(cx, |v, _| {
            assert_eq!(v.expanded_tools.contains(&0), expanded);
        });
        let row = cx.debug_bounds("tool-row-0").unwrap();
        let header = cx.debug_bounds("tool-toggle-0").unwrap();
        assert_eq!(row.size.height > header.size.height, expanded);
    }
    cx.simulate_resize(gpui::size(gpui::px(340.), gpui::px(480.)));
    cx.run_until_parked();
    for selector in ["read-group-1", "tool-toggle-2", "read-group-1"] {
        let point = cx.debug_bounds(selector).unwrap().center();
        cx.simulate_mouse_down(point, MouseButton::Left, Modifiers::default());
        cx.simulate_mouse_up(point, MouseButton::Left, Modifiers::default());
        cx.run_until_parked();
        if selector == "tool-toggle-2" {
            view.update(cx, |v, _| assert!(v.expanded_tools.contains(&2)));
        }
    }
    view.update(cx, |v, _| {
        assert!(v.expanded_tools.is_empty() && v.expanded_reads.is_empty())
    });
}

#[test]
fn process_status_stays_at_launch_across_turns() {
    use agentor_desktop_model::activity::{Activity, Cursor, Status};
    use agentor_protocol::{
        Progress, TaskIdentity, TaskProjection, TaskState, TaskType, ToolSummary,
    };
    let mut data = snapshot();
    data.partial_answer.clear();
    data.phase = SessionPhase::Idle;
    data.tasks = (0..18)
        .map(|local_number| TaskProjection {
            id: TaskIdentity {
                service: 1,
                task_type: TaskType::Process,
                local_number,
            },
            status: TaskState::Completed,
        })
        .collect();
    let mut vm = ViewModel::default();
    vm.sync(Some(1), Some(data.clone()), false, 0.);
    assert_eq!(vm.rows.len(), 2, "restored tasks are not new chat events");
    let mut log = Activity::default();
    let mut cursor = Cursor::default();
    for event in [
        Progress::ToolStarted {
            id: "call",
            name: "shell",
            arguments_json: r#"{"script":"cargo test"}"#,
        },
        Progress::ToolFinished {
            id: "call",
            name: "shell",
            ok: true,
        },
        Progress::ToolSummary {
            id: "call",
            name: "shell",
            summary: ToolSummary::Process {
                id: Some(17),
                elapsed_ms: 1,
            },
        },
    ] {
        cursor.record(&mut log, event, || 1, crate::activity::label);
    }
    log.end_turn();
    for (state, expected) in [
        (TaskState::Running, Status::Running),
        (TaskState::Failed, Status::Failed),
    ] {
        data.tasks[17].status = state;
        vm.activity = log.clone();
        vm.sync(Some(1), Some(data.clone()), false, 0.);
        assert!(
            matches!(&vm.rows[1], Row::Tool(status, text, _) if *status == expected && text.contains("cargo test") && !text.contains("#17"))
        );
        assert!(matches!(
            vm.rows.last(),
            Some(Row::Message(_, Role::Agent, _))
        ));
        assert_eq!(
            vm.rows
                .iter()
                .filter(|row| matches!(row, Row::Tool(_, text, _) | Row::Progress(_, text) if text.contains("cargo test")))
                .count(),
            1
        );
        Arc::make_mut(&mut data.messages).extend([
            DialogueMessage::User("Next".into()),
            DialogueMessage::Agent("Done".into()),
        ]);
    }
    vm.activity = Activity::from_restored([(
        1,
        "shell  cargo test · Process #17".into(),
        Some(true),
        Some(agentor_desktop_model::activity::ToolDetail {
            key: 0,
            id: "17".into(),
            summary: None,
            name: "shell".into(),
            arguments: "{}".into(),
            result: None,
            diff: None,
            images: Vec::new(),
        }),
    )]);
    data.tasks[17].status = TaskState::Running;
    vm.sync(Some(1), Some(data), false, 0.);
    assert!(matches!(vm.rows[1], Row::Tool(Status::Done, _, _)));
    assert!(matches!(
        vm.rows.last(),
        Some(Row::Progress(Status::Running, _))
    ));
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

fn snapshot() -> SessionSnapshot {
    SessionSnapshot {
        instance_id: SessionInstanceId(1),
        session_id: None,
        agent_id: None,
        tasks: vec![],
        active_command: None,
        queued_commands: vec![],
        revision: 1,
        phase: SessionPhase::WaitingForAnswer(Question {
            id: QuestionId(1),
            text: "Continue?".into(),
            multiple: false,
            options: vec![QuestionOption {
                id: "y".into(),
                label: "Yes".into(),
            }],
        }),
        messages: vec![
            DialogueMessage::User("Example?".into()),
            DialogueMessage::Agent("```rust\nlet n = 1;\n```".into()),
        ]
        .into(),
        partial_answer: "More...".into(),
        active_tool: None,
    }
}

#[test]
fn progress_survives_stream_commit_and_queue_drains() {
    use agentor_desktop_model::activity::{Cursor, Status};
    use agentor_protocol::Progress;
    let mut vm = ViewModel::default();
    let mut data = snapshot();
    Arc::make_mut(&mut data.messages).truncate(1);
    data.phase = SessionPhase::Running;
    data.partial_answer = "ДоПосле".into();
    let mut cursor = Cursor::default();
    for event in [
        Progress::TextDelta("До"),
        Progress::ModelStepEnded,
        Progress::ToolStarted {
            id: "1",
            name: "read",
            arguments_json: r#"{"path":"Cargo.toml"}"#,
        },
        Progress::ToolFinished {
            id: "1",
            name: "read",
            ok: true,
        },
        Progress::TextDelta("После"),
    ] {
        cursor.record(&mut vm.activity, event, || 1, crate::activity::label);
    }
    let mut log = vm.activity.clone();
    let queued = agentor_desktop_model::activity::QueuedMessage {
        id: agentor_desktop_model::activity::QueueId::Input(42),
        text: "next".into(),
        images: 1,
    };
    vm.activity.queued.push(queued.clone());
    vm.sync(Some(1), Some(data.clone()), false, 0.);
    assert!(
        matches!(&vm.rows[2], Row::Tool(Status::Done, label, detail) if label == "read  Cargo.toml" && detail.id == "1")
    );
    assert!(matches!(vm.rows[4], Row::Progress(Status::Running, _)));
    assert_eq!(vm.rows[5], Row::Queued(1, queued));
    let live = std::mem::take(&mut vm.rows);
    log.end_turn();
    vm.activity = log;
    data.phase = SessionPhase::Idle;
    data.partial_answer.clear();
    Arc::make_mut(&mut data.messages).extend([
        DialogueMessage::Agent("До".into()),
        DialogueMessage::Agent("После".into()),
    ]);
    vm.sync(Some(1), Some(data), false, 0.);
    assert_eq!(vm.rows, live[..4]);
}

#[test]
fn follow_only_near_bottom_or_on_switch_or_submission() {
    let mut vm = ViewModel::default();
    assert!(vm.sync(Some(1), None, false, 95.));
    assert!(!vm.sync(Some(1), Some(snapshot()), false, 5.));
    assert!(vm.sync(Some(1), None, false, 4.));
    assert!(vm.sync(Some(1), None, true, 95.));
    assert!(vm.sync(Some(2), None, false, 95.));
}

#[gpui::test]
fn follows_late_layout_and_activity_unless_scrolled_up(cx: &mut TestAppContext) {
    use gpui::{ListOffset, px};
    cx.update(gpui_component::init);
    let view = cx.new(|_| Conversation::default());
    let mut data = snapshot();
    data.messages = vec![DialogueMessage::Agent("Длинная строка ".repeat(200)); 30].into();
    data.phase = SessionPhase::Idle;
    data.partial_answer.clear();
    view.update(cx, |v, cx| v.sync(Some(1), Some(data.clone()), false, cx));
    let scroll = cx.update(|cx| view.read(cx).scroll.clone());
    struct Column(gpui::Entity<Conversation>);
    impl gpui::Render for Column {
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
    let column = cx.new(|_| Column(view.clone()));
    let (_, cx) = cx.add_window_view(|w, cx| Root::new(column, w, cx));
    cx.simulate_resize(gpui::size(gpui::px(640.), gpui::px(300.)));
    cx.run_until_parked();
    assert_eq!(scroll.logical_scroll_top().item_ix, 30);
    // A narrower pane reflows the Markdown without a new snapshot.
    cx.simulate_resize(gpui::size(px(360.), px(300.)));
    cx.run_until_parked();
    assert_eq!(scroll.logical_scroll_top().item_ix, 30);
    Arc::make_mut(&mut data.messages).push(DialogueMessage::User("Next".into()));
    view.update(cx, |v, cx| v.sync(Some(1), Some(data.clone()), false, cx));
    cx.run_until_parked();
    assert_eq!(scroll.logical_scroll_top().item_ix, 31);

    scroll.scroll_to(ListOffset {
        item_ix: 28,
        offset_in_item: px(120.),
    });
    Arc::make_mut(&mut data.messages).push(DialogueMessage::Agent("Done".into()));
    view.update(cx, |v, cx| v.sync(Some(1), Some(data.clone()), false, cx));
    cx.run_until_parked();
    let anchor = scroll.logical_scroll_top();
    assert_eq!(anchor.item_ix, 28);
    assert_eq!(anchor.offset_in_item, px(120.));

    view.update(cx, |v, cx| v.sync(Some(1), Some(data.clone()), true, cx));
    cx.run_until_parked();
    assert_eq!(scroll.logical_scroll_top().item_ix, 32);

    view.update(cx, |v, cx| v.sync(Some(2), Some(data), false, cx));
    cx.run_until_parked();
    assert_eq!(scroll.logical_scroll_top().item_ix, 32);
}

#[test]
fn transcript_replaces_stream_and_removes_resolved_question() {
    let mut vm = ViewModel::default();
    let mut data = snapshot();
    vm.sync(Some(1), Some(data.clone()), false, 0.);
    assert_eq!(
        vm.rows,
        [
            Row::Message(0, Role::User, "Example?".into()),
            Row::Message(1, Role::Agent, "```rust\nlet n = 1;\n```".into()),
            Row::Message(2, Role::Agent, "More...".into()),
            Row::Message(3, Role::Question, "Continue?".into()),
            Row::OptionLabel("Yes".into()),
        ]
    );
    data.partial_answer.clear();
    data.phase = SessionPhase::Idle;
    Arc::make_mut(&mut data.messages).push(DialogueMessage::Agent("More examples".into()));
    vm.sync(Some(1), Some(data), false, 0.);
    assert_eq!(vm.rows.len(), 3);
    assert_eq!(
        vm.rows[2],
        Row::Message(2, Role::Agent, "More examples".into())
    );
    vm.sync(None, None, false, 0.);
    assert!(vm.rows.is_empty());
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
    use agentor_desktop_model::activity::{Activity, Cursor};
    use agentor_protocol::Progress;
    use agentor_runtime::media::MediaStore;
    use gpui::{Modifiers, MouseButton};

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let store = MediaStore::new(&root);
    let attachment = store.rgba(64, 48, vec![255; 64 * 48 * 4]).unwrap();
    let result = store.rgba(100, 64, vec![220; 100 * 64 * 4]).unwrap();
    cx.update(|app| {
        gpui_component::init(app);
        app.set_global(super::images::OpenProbe(Default::default()));
    });
    let view = cx.new(|cx| {
        let mut view = Conversation {
            media_root: Some(root.clone()),
            ..Default::default()
        };
        let mut data = snapshot();
        data.phase = SessionPhase::Idle;
        data.messages = vec![DialogueMessage::UserMedia {
            text: String::new(),
            images: vec![attachment.clone()],
        }]
        .into();
        let mut activity = Activity::default();
        let mut cursor = Cursor::default();
        for event in [
            Progress::ToolStarted {
                id: "image",
                name: "view_image",
                arguments_json: "{}",
            },
            Progress::ToolImages {
                id: "image",
                images: std::slice::from_ref(&result),
            },
            Progress::ToolFinished {
                id: "image",
                name: "view_image",
                ok: true,
            },
        ] {
            cursor.record_at(&mut activity, event, 1, crate::activity::label);
        }
        view.activity(activity);
        view.sync(Some(1), Some(data), false, cx);
        view
    });
    let column = cx.new(|_| TranscriptColumn(view));
    let (_, cx) = cx.add_window_view(|w, cx| Root::new(column, w, cx));
    cx.simulate_resize(gpui::size(gpui::px(640.), gpui::px(480.)));
    cx.run_until_parked();
    for image in [&attachment, &result] {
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
        for image in [attachment, result] {
            assert!(bytes.contains(&store.load(&image).unwrap()));
        }
    });
}

#[gpui::test]
fn long_heading_and_table_reflow_with_the_column(cx: &mut TestAppContext) {
    cx.update(gpui_component::init);
    let view = cx.new(|_| Conversation::default());
    let mut data = snapshot();
    data.phase = SessionPhase::Idle;
    data.partial_answer.clear();
    let heading =
        "## Важный момент — безопасное изменение настроек собственной среды после запуска\n\n";
    let table = "Момент | Пример\n---|---\nСо следующего пользовательского хода | Совместимое изменение представления контекста после запуска\n\n";
    data.messages = vec![DialogueMessage::Agent(format!(
        "{heading}{table}Продолжение"
    ))]
    .into();
    view.update(cx, |v, cx| v.sync(Some(1), Some(data), false, cx));
    let column = cx.new(|_| TranscriptColumn(view));
    let (_, cx) = cx.add_window_view(|w, cx| Root::new(column, w, cx));
    let mut wide = None;
    for width in [740., 360.] {
        cx.simulate_resize(gpui::size(gpui::px(width), gpui::px(900.)));
        cx.run_until_parked();
        let h = cx.debug_bounds("md-0-0").unwrap();
        let grid = cx.debug_bounds("md-0-1").unwrap();
        let tail = cx.debug_bounds("md-0-2").unwrap();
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
    let mut data = snapshot();
    data.messages = vec![
        DialogueMessage::User("Да".into()),
        DialogueMessage::Agent("Проверяю.".into()),
        DialogueMessage::User("Длинное сообщение с переносами. ".repeat(6)),
    ]
    .into();
    view.update(cx, |view, cx| view.sync(Some(1), Some(data), false, cx));
    let column = cx.new(|_| TranscriptColumn(view));
    let (_, cx) = cx.add_window_view(|w, cx| Root::new(column, w, cx));
    for width in [720., 360.] {
        cx.simulate_resize(gpui::size(gpui::px(width), gpui::px(1000.)));
        cx.run_until_parked();
        let short = cx.debug_bounds("chat-block-0").unwrap();
        let reply = cx.debug_bounds("chat-block-1").unwrap();
        let long = cx.debug_bounds("chat-block-2").unwrap();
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
    let mut data = snapshot();
    let paragraph = "Проверил ещё и Desktop. ".repeat(18);
    data.messages = vec![
        DialogueMessage::Agent("До\n\nПосле".into()),
        DialogueMessage::Agent(format!(
            "До\n\n- {}\n- **Второй**\n- `третий`\n\nПосле",
            "длинный пункт ".repeat(24)
        )),
        DialogueMessage::Agent(format!("{paragraph}\n\n{paragraph}")),
        DialogueMessage::Agent(format!("- {paragraph}\n\n  {paragraph}")),
        DialogueMessage::Agent(format!("1. Коротко\n\n   {paragraph}\n\n   {paragraph}")),
        DialogueMessage::Agent(format!("> {paragraph}\n>\n> {paragraph}")),
        DialogueMessage::Agent(format!(
            "- **Tasks** — {paragraph}\n- **Agents** — {paragraph}\n- **Context** — {paragraph}"
        )),
        DialogueMessage::Agent("Следующее сообщение".into()),
    ]
    .into();
    view.update(cx, |view, cx| view.sync(Some(1), Some(data), false, cx));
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
    view.update(cx, |view, cx| {
        view.sync(Some(1), Some(snapshot()), false, cx)
    });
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
    let mut data = snapshot();
    data.phase = SessionPhase::Idle;
    data.partial_answer.clear();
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
        data.instance_id = SessionInstanceId(2);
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
    let mut data = snapshot();
    data.phase = SessionPhase::Idle;
    data.partial_answer.clear();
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
    let mut data = snapshot();
    data.phase = SessionPhase::Idle;
    data.partial_answer.clear();
    const COUNT: usize = 100_000;
    data.messages = (0..COUNT)
        .map(|i| DialogueMessage::Agent(format!("Message {i}\n\n```rust\nlet n = {i};\n```")))
        .collect::<Vec<_>>()
        .into();
    view.update(cx, |v, cx| v.sync(Some(1), Some(data), false, cx));
    let column = cx.new(|_| TranscriptColumn(view.clone()));
    let (_, cx) = cx.add_window_view(|w, cx| Root::new(column, w, cx));
    cx.simulate_resize(gpui::size(gpui::px(640.), gpui::px(360.)));
    cx.run_until_parked();
    use super::PAGE_MESSAGES;
    view.update(cx, |v, cx| {
        assert_eq!(v.scroll.item_count(), PAGE_MESSAGES);
        assert_eq!(v.scroll.logical_scroll_top().item_ix, PAGE_MESSAGES);
        assert_eq!(v.message_row(COUNT - PAGE_MESSAGES), Some(0));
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
        assert_eq!(anchor.item_ix, PAGE_MESSAGES + 2);
        assert_eq!(anchor.offset_in_item, gpui::px(12.));
        assert_eq!(v.message_row(COUNT - PAGE_MESSAGES), Some(PAGE_MESSAGES));
        v.scroll.scroll_to(gpui::ListOffset::default());
        cx.notify();
    });
    cx.run_until_parked();
    cx.update(|_, cx| {
        let v = view.read(cx);
        assert_eq!(v.scroll.logical_scroll_top().item_ix, 0);
        assert!(v.scroll.bounds_for_item(0).is_some());
        assert_eq!(v.message_row(COUNT - 2 * PAGE_MESSAGES), Some(0));
        assert!((1..100).contains(&v.rendered_rows), "{}", v.rendered_rows);
    });
}
