use super::{Conversation, Role, Row, ViewModel};
use agentor_protocol::{
    DialogueMessage, Question, QuestionId, QuestionOption, SessionInstanceId, SessionPhase,
    SessionSnapshot,
};
use gpui::{AppContext, TestAppContext};
use gpui_component::Root;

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
            matches!(&vm.rows[1], Row::Progress(status, text) if *status == expected && text.contains("cargo test") && text.contains("#17"))
        );
        assert!(matches!(
            vm.rows.last(),
            Some(Row::Message(_, Role::Agent, _))
        ));
        assert_eq!(
            vm.rows
                .iter()
                .filter(|row| matches!(row, Row::Progress(_, text) if text.contains("#17")))
                .count(),
            1
        );
        data.messages.extend([
            DialogueMessage::User("Next".into()),
            DialogueMessage::Agent("Done".into()),
        ]);
    }
    log.finish_restore();
    vm.activity = log;
    data.tasks[17].status = TaskState::Running;
    vm.sync(Some(1), Some(data), false, 0.);
    assert!(matches!(vm.rows[1], Row::Progress(Status::Done, _)));
    assert!(matches!(
        vm.rows.last(),
        Some(Row::Progress(Status::Running, _))
    ));
}

#[test]
fn lists_use_separate_paragraphs_without_rewriting_code() {
    let source = "До\n- **Tasks** — первая\n- **Agents** — вторая\n  - `Context`\n\n```sh\n- not a list\n```\n\n3. Первый\n4. Второй";
    let rendered = super::model::markdown(&source.into());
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
        ],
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
    data.messages.truncate(1);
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
    assert_eq!(
        vm.rows[2],
        Row::Progress(Status::Done, "read  Cargo.toml".into())
    );
    assert!(matches!(vm.rows[4], Row::Progress(Status::Running, _)));
    assert_eq!(vm.rows[5], Row::Queued(1, queued));
    let live = std::mem::take(&mut vm.rows);
    log.end_turn();
    vm.activity = log;
    data.phase = SessionPhase::Idle;
    data.partial_answer.clear();
    data.messages.extend([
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
    use agentor_desktop_model::activity::Status;
    cx.update(gpui_component::init);
    let view = cx.new(|_| Conversation::default());
    let mut data = snapshot();
    data.messages = vec![DialogueMessage::Agent("Длинная строка ".repeat(200))];
    view.update(cx, |v, cx| v.sync(Some(1), Some(data), false, cx));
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
    let bottom = || -scroll.max_offset().height;
    assert!(bottom() < gpui::px(-200.));
    assert_eq!(scroll.offset().y, bottom());
    let previous = bottom();
    // The same snapshot can grow after sync (Markdown reflow or a narrower pane).
    cx.simulate_resize(gpui::size(gpui::px(360.), gpui::px(300.)));
    cx.run_until_parked();
    assert!(bottom() < previous);
    assert_eq!(scroll.offset().y, bottom());
    for reading in [false, true, false] {
        let position = bottom() + gpui::px(if reading { 120. } else { 0. });
        scroll.set_offset(gpui::point(gpui::px(0.), position));
        let previous = bottom();
        view.update(cx, |v, cx| {
            v.vm.rows
                .push(Row::Progress(Status::Running, "cargo test".into()));
            cx.notify();
        });
        cx.run_until_parked();
        assert!(bottom() < previous);
        assert_eq!(scroll.offset().y, if reading { position } else { bottom() });
    }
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
    data.messages
        .push(DialogueMessage::Agent("More examples".into()));
    vm.sync(Some(1), Some(data), false, 0.);
    assert_eq!(vm.rows.len(), 3);
    assert_eq!(
        vm.rows[2],
        Row::Message(2, Role::Agent, "More examples".into())
    );
    vm.sync(None, None, false, 0.);
    assert!(vm.rows.is_empty());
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
    ];
    view.update(cx, |view, cx| view.sync(Some(1), Some(data), false, cx));
    let (_, cx) = cx.add_window_view(|w, cx| Root::new(view.clone(), w, cx));
    let mut heights = Vec::new();
    for width in [660., 420., 660.] {
        cx.simulate_resize(gpui::size(gpui::px(width), gpui::px(300.)));
        cx.run_until_parked();
        cx.update(|_, cx| {
            let scroll = &view.read(cx).scroll;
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
    let (_, cx) = cx.add_window_view(|window, cx| Root::new(view.clone(), window, cx));
    cx.run_until_parked();
    cx.update(|_, cx| assert_eq!(view.read(cx).scroll.children_count(), 5));
}
