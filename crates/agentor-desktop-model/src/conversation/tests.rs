use super::*;
use crate::activity::Cursor;
use agentor_protocol::{ActiveTool, Progress, TaskIdentity, ToolSummary};

fn snapshot(messages: Vec<DialogueMessage>) -> SessionSnapshot {
    SessionSnapshot {
        instance_id: SessionInstanceId(1),
        session_id: None,
        agent_id: None,
        tasks: vec![],
        active_command: None,
        queued_commands: vec![],
        revision: 0,
        phase: SessionPhase::Running,
        messages: messages.into(),
        partial_answer: String::new(),
        active_tool: None,
    }
}

#[test]
fn text_deltas_retain_long_committed_prefix_and_reproject_live_rows() {
    let mut snapshot = snapshot(vec![DialogueMessage::User("committed".into()); 10_000]);
    let mut activity = Activity::default();
    let mut cursor = Cursor::default();
    let mut vm = ViewModel::default();
    let base = snapshot.messages.len();
    cursor.record_at(
        &mut activity,
        Progress::McpProgress("old"),
        100,
        |_, _| unreachable!(),
    );
    cursor.record(
        &mut activity,
        Progress::TextDelta("До"),
        || base,
        |_, _| unreachable!(),
    );
    cursor.record_at(
        &mut activity,
        Progress::ModelStepEnded,
        base,
        |_, _| unreachable!(),
    );
    cursor.record_at(
        &mut activity,
        Progress::McpProgress("between"),
        base + 1,
        |_, _| unreachable!(),
    );
    vm.activity = activity.clone();
    vm.sync(Some(1), Some(snapshot.clone()), false, 100.);
    let committed = vm.committed.as_ref().unwrap();
    assert_eq!(committed.row_count, 10_001);
    assert!(Arc::ptr_eq(&committed.messages, &snapshot.messages));
    assert!(Arc::ptr_eq(&committed.steps, &activity.steps));
    let Row::Message(_, _, first) = &vm.rows[0] else {
        panic!()
    };
    let first_ptr = first.as_ptr();

    snapshot.partial_answer = "До".into();
    for _ in 0..32 {
        snapshot.revision += 1;
        snapshot.partial_answer.push_str("После");
        vm.activity = activity.clone();
        vm.sync(Some(1), Some(snapshot.clone()), false, 100.);
        let Row::Message(_, _, text) = &vm.rows[0] else {
            panic!()
        };
        assert_eq!(text.as_ptr(), first_ptr);
        assert_eq!(vm.rows[100], Row::Progress(Status::Info, "old".into()));
        assert_eq!(
            vm.rows[base + 1],
            Row::Message(base, Role::Agent, "До".into())
        );
        assert_eq!(
            vm.rows[base + 2],
            Row::Progress(Status::Info, "between".into())
        );
        assert_eq!(
            vm.rows[base + 3],
            Row::Message(
                base + 1,
                Role::Agent,
                snapshot.partial_answer["До".len()..].into()
            )
        );
    }
}

#[test]
fn changing_window_reprojects_steps_without_renumbering_messages() {
    let snapshot = snapshot(vec![DialogueMessage::User("message".into()); 4]);
    let mut activity = Activity::default();
    let mut cursor = Cursor::default();
    for (anchor, text) in [
        (1, "hidden"),
        (2, "edge"),
        (3, "last"),
        (1, "earlier replay"),
    ] {
        cursor.record_at(
            &mut activity,
            Progress::McpProgress(text),
            anchor,
            |_, _| unreachable!(),
        );
    }
    let mut vm = ViewModel {
        activity: activity.clone(),
        ..Default::default()
    };
    vm.sync_window(Some(1), Some(snapshot.clone()), false, 100., 2);
    assert_eq!(
        &vm.rows[..4],
        &[
            Row::Progress(Status::Info, "edge".into()),
            Row::Message(2, Role::User, "message".into()),
            Row::Progress(Status::Info, "last".into()),
            Row::Message(3, Role::User, "message".into()),
        ]
    );
    assert_eq!(vm.rows.len(), 5);
    vm.activity = activity;
    assert!(!vm.sync_window(Some(1), Some(snapshot), false, 100., 1));
    assert_eq!(
        &vm.rows[..7],
        &[
            Row::Progress(Status::Info, "hidden".into()),
            Row::Message(1, Role::User, "message".into()),
            Row::Progress(Status::Info, "edge".into()),
            Row::Message(2, Role::User, "message".into()),
            Row::Progress(Status::Info, "last".into()),
            Row::Progress(Status::Info, "earlier replay".into()),
            Row::Message(3, Role::User, "message".into()),
        ]
    );
}

#[test]
fn committed_process_row_tracks_task_updates_and_suppresses_duplicate_tool() {
    let mut snapshot = snapshot(vec![DialogueMessage::User("message".into())]);
    snapshot.active_tool = Some(ActiveTool {
        id: "run".into(),
        name: "shell".into(),
    });
    let mut activity = Activity::default();
    let mut cursor = Cursor::default();
    cursor.record_at(
        &mut activity,
        Progress::ToolStarted {
            id: "run",
            name: "shell",
            arguments_json: "{}",
        },
        0,
        |name, _| name.into(),
    );
    cursor.record_at(
        &mut activity,
        Progress::ToolSummary {
            id: "run",
            name: "shell",
            summary: ToolSummary::Process {
                id: Some(7),
                elapsed_ms: 0,
            },
        },
        0,
        |_, _| unreachable!(),
    );
    snapshot.tasks.push(TaskProjection {
        id: TaskIdentity {
            service: 1,
            task_type: TaskType::Process,
            local_number: 7,
        },
        status: TaskState::Running,
    });
    let mut vm = ViewModel {
        activity: activity.clone(),
        ..Default::default()
    };
    vm.sync(Some(1), Some(snapshot.clone()), false, 0.);
    assert_eq!(vm.rows.len(), 3);
    assert!(
        matches!(&vm.rows[0], Row::Tool(Status::Running, label, _) if label == "shell · Process #7")
    );
    snapshot.tasks[0].status = TaskState::Completed;
    vm.activity = activity;
    vm.sync(Some(1), Some(snapshot), false, 0.);
    assert_eq!(vm.rows.len(), 3);
    assert!(
        matches!(&vm.rows[0], Row::Tool(Status::Done, label, _) if label == "shell · Process #7")
    );
}
