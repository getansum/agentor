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
fn recovery_summary_separates_interrupted_turns_and_unknown_outcomes() {
    assert_eq!(RecoveryNotice::default().summary(), None);
    let summary = |interrupted_turns, unknown_actions| {
        RecoveryNotice {
            interrupted_turns,
            unknown_actions,
        }
        .summary()
    };
    assert_eq!(summary(1, 0).as_deref(), Some("1 interrupted turn"));
    assert_eq!(
        summary(0, 1).as_deref(),
        Some("1 action with an unknown outcome")
    );
    assert_eq!(
        summary(2, 3).as_deref(),
        Some("2 interrupted turns · 3 actions with unknown outcomes")
    );
}

#[test]
fn reads_group_only_adjacent_successes_and_keep_individual_keys() {
    let mut vm = ViewModel::default();
    let mut cursor = Cursor::default();
    for (id, ok) in [
        ("a", Some(true)),
        ("b", Some(true)),
        ("c", Some(false)),
        ("d", Some(true)),
        ("e", None),
    ] {
        cursor.record_at(
            &mut vm.activity,
            Progress::ToolStarted {
                id,
                name: "read",
                arguments_json: "{}",
            },
            0,
            |_, _| id.into(),
        );
        if let Some(ok) = ok {
            cursor.record_at(
                &mut vm.activity,
                Progress::ToolFinished {
                    id,
                    name: "read",
                    ok,
                },
                0,
                |_, _| unreachable!(),
            );
        }
    }
    vm.sync(Some(1), Some(snapshot(vec![])), false, 0.);
    assert!(
        matches!(&vm.rows[..], [Row::Reads(group), Row::Tool(Status::Failed, ..), Row::Tool(Status::Done, ..), Row::Tool(Status::Running, ..), Row::Progress(Status::Running, _)] if group.iter().map(|tool| tool.key).collect::<Vec<_>>() == [0, 1]),
        "{:?}",
        vm.rows
    );
}

#[test]
fn live_subagent_row_keeps_the_id_separate_from_its_label() {
    let mut vm = ViewModel::default();
    vm.activity.agents.agents.push(crate::agents::Agent {
        id: "review".into(),
        profile: "reviewer".into(),
        phase: SessionPhase::Running,
        inspection: None,
    });
    vm.sync(Some(1), Some(snapshot(vec![])), false, 0.);
    assert!(vm.rows.iter().any(|row| matches!(row,
        Row::Subagent(Status::Running, id, label) if id == "review" && label.contains("reviewer")
    )));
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
fn streaming_resumes_after_guidance_without_moving_prior_steps() {
    let mut snapshot = snapshot(vec![DialogueMessage::User("start".into())]);
    let mut activity = Activity::default();
    let mut cursor = Cursor::default();
    let mut record = |activity: &mut Activity, base, event| {
        cursor.record(activity, event, || base, |_, _| unreachable!());
    };
    for event in [
        Progress::TextDelta("До"),
        Progress::ModelStepEnded,
        Progress::McpProgress("first tool"),
    ] {
        record(&mut activity, 1, event);
    }
    Arc::make_mut(&mut snapshot.messages).extend([
        DialogueMessage::Agent("До".into()),
        DialogueMessage::User("guidance".into()),
    ]);
    for event in [
        Progress::Steering("guidance"),
        Progress::TextDelta("После"),
        Progress::ModelStepEnded,
        Progress::McpProgress("second tool"),
        Progress::TextDelta("Final"),
    ] {
        record(&mut activity, 3, event);
    }
    snapshot.partial_answer = "ПослеFinal".into();
    let mut vm = ViewModel {
        activity,
        ..ViewModel::default()
    };
    vm.sync(Some(1), Some(snapshot), false, 0.);
    assert_eq!(
        vm.rows,
        [
            Row::Message(0, Role::User, "start".into()),
            Row::Message(1, Role::Agent, "До".into()),
            Row::Progress(Status::Info, "first tool".into()),
            Row::Message(2, Role::User, "guidance".into()),
            Row::Message(3, Role::Agent, "После".into()),
            Row::Progress(Status::Info, "second tool".into()),
            Row::Message(4, Role::Agent, "Final".into()),
            Row::Progress(Status::Running, "Agentor is working…".into()),
        ]
    );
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
    assert!(matches!(&vm.rows[0], Row::Tool(Status::Running, label, _) if label == "shell"));
    snapshot.tasks[0].status = TaskState::Completed;
    vm.activity = activity;
    vm.sync(Some(1), Some(snapshot), false, 0.);
    assert_eq!(vm.rows.len(), 3);
    assert!(matches!(&vm.rows[0], Row::Tool(Status::Done, label, _) if label == "shell"));
}
