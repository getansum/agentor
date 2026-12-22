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
fn reasoning_blocks_precede_their_assistant_message_and_never_enter_the_dialogue() {
    use crate::activity::Reasoning;
    let mut data = snapshot(vec![DialogueMessage::User("question".into())]);
    let mut activity = Activity::default();
    let mut cursor = Cursor::default();
    let mut record = |activity: &mut Activity, event| {
        cursor.record(activity, event, || 1, |_, _| unreachable!());
    };
    // Step 1: reasoning, then text. Step 2: more reasoning, then text.
    for event in [
        Progress::ReasoningDelta("Weighing "),
        Progress::ReasoningDelta("options"),
        Progress::TextDelta("Answer"),
        Progress::ModelStepEnded,
        Progress::ReasoningDelta("Refining"),
        Progress::TextDelta(" more"),
        Progress::ModelStepEnded,
    ] {
        record(&mut activity, event);
    }
    data.partial_answer = "Answer more".into();
    let mut vm = ViewModel {
        activity: activity.clone(),
        ..ViewModel::default()
    };
    vm.sync(Some(1), Some(data.clone()), false, 0.);
    let block = |key: usize, order: usize, after: usize, text: &str| {
        Row::Thinking(Arc::new(Reasoning {
            key,
            after,
            text: text.into(),
            running: false,
            order,
        }))
    };
    // Text of separate model steps stays separate assistant messages (the dialogue
    // contract); each block precedes the message of its own model step, so the
    // turn reads in the order the events arrived.
    assert_eq!(
        vm.rows,
        [
            Row::Message(0, Role::User, "question".into()),
            block(0, 0, 1, "Weighing options"),
            Row::Message(1, Role::Agent, "Answer".into()),
            block(1, 1, 2, "Refining"),
            Row::Message(2, Role::Agent, " more".into()),
            Row::Progress(Status::Running, "Agentor is working…".into()),
        ]
    );
    // Once the turn commits, the blocks stay above their own assistant messages.
    Arc::make_mut(&mut data.messages).push(DialogueMessage::Agent("Answer".into()));
    Arc::make_mut(&mut data.messages).push(DialogueMessage::Agent(" more".into()));
    data.partial_answer.clear();
    data.phase = SessionPhase::Idle;
    activity.end_turn();
    vm.activity = activity;
    vm.sync(Some(1), Some(data), false, 0.);
    assert_eq!(
        vm.rows,
        [
            Row::Message(0, Role::User, "question".into()),
            block(0, 0, 1, "Weighing options"),
            Row::Message(1, Role::Agent, "Answer".into()),
            block(1, 1, 2, "Refining"),
            Row::Message(2, Role::Agent, " more".into()),
        ]
    );
    // Reasoning never enters the dialogue: the committed messages carry text only
    // and both blocks were projected (consumed) above the assistant messages.
    let committed = vm.committed.as_ref().unwrap();
    assert_eq!(committed.messages.len(), 3);
    assert_eq!(committed.reasoning_count, 2);
    assert_eq!(
        vm.rows
            .iter()
            .filter(|row| matches!(row, Row::Thinking(_)))
            .count(),
        2
    );
}

/// Regression: reasoning blocks follow the tool calls of earlier model steps
/// instead of piling up at the top of the turn. Steps that wrote no text share
/// one anchor, so the recording order decides.
#[test]
fn reasoning_interleaves_with_tool_calls_in_arrival_order() {
    let mut data = snapshot(vec![DialogueMessage::User("run it".into())]);
    let mut activity = Activity::default();
    let mut cursor = Cursor::default();
    let mut record = |activity: &mut Activity, event| {
        cursor.record(activity, event, || 1, |name, _| name.to_owned());
    };
    // Two steps of reasoning + tool calls, then the reply.
    for event in [
        Progress::ReasoningDelta("Checking "),
        Progress::ReasoningDelta("the tree"),
        Progress::ToolStarted {
            id: "grep",
            name: "grep",
            arguments_json: "{}",
        },
        Progress::ToolFinished {
            id: "grep",
            name: "grep",
            ok: true,
        },
        Progress::ModelStepEnded,
        Progress::ReasoningDelta("Now reading"),
        Progress::ToolStarted {
            id: "read",
            name: "read",
            arguments_json: "{}",
        },
        Progress::ToolFinished {
            id: "read",
            name: "read",
            ok: true,
        },
        Progress::ModelStepEnded,
    ] {
        record(&mut activity, event);
    }
    let mut vm = ViewModel {
        activity: activity.clone(),
        ..ViewModel::default()
    };
    // Live, before any text arrives, the feed already interleaves.
    vm.sync(Some(1), Some(data.clone()), false, 0.);
    assert_eq!(
        vm.rows,
        [
            Row::Message(0, Role::User, "run it".into()),
            Row::Thinking(Arc::new(crate::activity::Reasoning {
                key: 0,
                after: 1,
                text: "Checking the tree".into(),
                running: false,
                order: 0,
            })),
            Row::Tool(
                Status::Done,
                "grep".into(),
                activity.steps[0].tool.clone().unwrap()
            ),
            Row::Thinking(Arc::new(crate::activity::Reasoning {
                key: 1,
                after: 1,
                text: "Now reading".into(),
                running: false,
                order: 2,
            })),
            Row::Tool(
                Status::Done,
                "read".into(),
                activity.steps[1].tool.clone().unwrap()
            ),
            Row::Progress(Status::Running, "Agentor is working…".into()),
        ]
    );
    // The reply is the message the whole activity preceded.
    record(&mut activity, Progress::TextDelta("Done."));
    record(&mut activity, Progress::ModelStepEnded);
    data.partial_answer = "Done.".into();
    vm.activity = activity.clone();
    vm.sync(Some(1), Some(data), false, 0.);
    assert_eq!(
        vm.rows,
        [
            Row::Message(0, Role::User, "run it".into()),
            Row::Thinking(Arc::new(crate::activity::Reasoning {
                key: 0,
                after: 1,
                text: "Checking the tree".into(),
                running: false,
                order: 0,
            })),
            Row::Tool(
                Status::Done,
                "grep".into(),
                activity.steps[0].tool.clone().unwrap()
            ),
            Row::Thinking(Arc::new(crate::activity::Reasoning {
                key: 1,
                after: 1,
                text: "Now reading".into(),
                running: false,
                order: 2,
            })),
            Row::Tool(
                Status::Done,
                "read".into(),
                activity.steps[1].tool.clone().unwrap()
            ),
            Row::Message(1, Role::Agent, "Done.".into()),
            Row::Progress(Status::Running, "Agentor is working…".into()),
        ]
    );
}

/// Prose the model writes for the operator is shown as an ordinary message,
/// whether or not the same step called tools; text that follows tool results
/// is a separate message.
#[test]
fn prose_written_alongside_tool_calls_shows_as_a_message_like_the_reply() {
    let mut snapshot = snapshot(vec![DialogueMessage::User("next stage".into())]);
    let mut activity = Activity::default();
    let mut cursor = Cursor::default();
    let mut record = |activity: &mut Activity, event| {
        cursor.record(activity, event, || 1, |name, _| name.to_owned());
    };
    // Step 1: prose + tool calls (one model response). Step 2: tools only.
    // Step 3: the reply after the tool results, without calls.
    for event in [
        Progress::TextDelta("План ясен: смотрю дерево."),
        Progress::ToolStarted {
            id: "read",
            name: "read",
            arguments_json: r#"{"path":"lib.rs"}"#,
        },
        Progress::ModelStepEnded,
        Progress::ToolFinished {
            id: "read",
            name: "read",
            ok: true,
        },
        Progress::ModelStepEnded,
        Progress::TextDelta("Готово: исправлено."),
        Progress::ModelStepEnded,
    ] {
        record(&mut activity, event);
    }
    snapshot.partial_answer = "План ясен: смотрю дерево.Готово: исправлено.".into();
    let mut vm = ViewModel {
        activity: activity.clone(),
        ..ViewModel::default()
    };
    vm.sync(Some(1), Some(snapshot.clone()), false, 0.);
    assert_eq!(vm.rows[0], Row::Message(0, Role::User, "next stage".into()));
    // The tools precede the message of their step; the prose is a message.
    assert!(matches!(&vm.rows[1], Row::Tool(Status::Done, _, _)));
    assert_eq!(
        vm.rows[2],
        Row::Message(1, Role::Agent, "План ясен: смотрю дерево.".into())
    );
    assert_eq!(
        vm.rows[3],
        Row::Message(2, Role::Agent, "Готово: исправлено.".into())
    );
    // Once the turn commits, the dialogue keeps both texts as messages.
    Arc::make_mut(&mut snapshot.messages).extend([
        DialogueMessage::Agent("План ясен: смотрю дерево.".into()),
        DialogueMessage::Agent("".into()),
        DialogueMessage::Agent("Готово: исправлено.".into()),
    ]);
    snapshot.partial_answer.clear();
    snapshot.phase = SessionPhase::Idle;
    activity.end_turn();
    vm.activity = activity;
    vm.sync(Some(1), Some(snapshot), false, 0.);
    assert_eq!(
        vm.rows
            .iter()
            .filter(|row| matches!(row, Row::Message(_, Role::Agent, _)))
            .map(|row| match row {
                Row::Message(_, _, text) => text.as_str(),
                _ => unreachable!(),
            })
            .collect::<Vec<_>>(),
        ["План ясен: смотрю дерево.", "Готово: исправлено."]
    );
}

/// Regression: a blank streaming segment (providers sometimes emit an empty
/// agent message next to tool calls) must not create a bubble.
#[test]
fn blank_streamed_text_and_blank_committed_messages_are_not_shown() {
    let mut snapshot = snapshot(vec![DialogueMessage::User("go".into())]);
    let mut activity = Activity::default();
    let mut cursor = Cursor::default();
    let mut record = |activity: &mut Activity, event| {
        cursor.record(activity, event, || 1, |name, _| name.to_owned());
    };
    record(&mut activity, Progress::TextDelta("   "));
    snapshot.partial_answer = "   ".into();
    let mut vm = ViewModel {
        activity: activity.clone(),
        ..ViewModel::default()
    };
    vm.sync(Some(1), Some(snapshot.clone()), false, 0.);
    assert_eq!(
        vm.rows,
        [
            Row::Message(0, Role::User, "go".into()),
            Row::Progress(Status::Running, "Agentor is working…".into()),
        ]
    );
    // The whitespace is committed into the dialogue; still no agent bubble.
    Arc::make_mut(&mut snapshot.messages).push(DialogueMessage::Agent("   ".into()));
    snapshot.partial_answer.clear();
    snapshot.phase = SessionPhase::Idle;
    activity.end_turn();
    vm.activity = activity;
    vm.sync(Some(1), Some(snapshot), false, 0.);
    assert_eq!(vm.rows, [Row::Message(0, Role::User, "go".into())]);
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
