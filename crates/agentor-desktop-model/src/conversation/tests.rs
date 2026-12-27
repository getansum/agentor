use super::*;
use crate::fixtures::{Conversation, result};
use agentor_protocol::{
    Question, QuestionId, QuestionOption, TaskIdentity, TaskProjection, TextState,
    ToolResultRecord, TurnOutcome,
};
use serde_json::json;

/// The rows in words, so that a test reads as the conversation does.
fn shape(rows: &[Row]) -> Vec<String> {
    rows.iter()
        .map(|row| match row {
            Row::Message(entry) => match &entry.item {
                TranscriptItem::User { text, .. } => format!("user {text}"),
                TranscriptItem::Agent {
                    text,
                    state: TextState::Partial,
                    ..
                } => format!("agent {text} (partial)"),
                TranscriptItem::Agent { text, .. } => format!("agent {text}"),
                other => panic!("not a message: {other:?}"),
            },
            Row::Thinking(entry) => match &entry.item {
                TranscriptItem::Reasoning { text, .. } => format!("thinking {text}"),
                other => panic!("not reasoning: {other:?}"),
            },
            Row::Tool(status, tool) => format!("{} {status:?}", tool.call_id),
            Row::Reads(group) => {
                let ids: Vec<_> = group.iter().map(|tool| tool.call_id.as_str()).collect();
                format!("reads {}", ids.join(" "))
            }
            Row::Progress(status, text) => format!("{status:?}: {text}"),
            Row::Subagent(status, id, label) => format!("{status:?} {id}: {label}"),
            Row::Question(text) => format!("question {text}"),
            Row::OptionLabel(text) => format!("option {text}"),
            Row::Queued(position, message) => format!("queued {position} {}", message.text),
        })
        .collect()
}

fn rows(conversation: &Conversation, phase: SessionPhase) -> Vec<String> {
    let mut vm = ViewModel::default();
    vm.sync(Some(1), Some(&conversation.view(phase)), false, 0.);
    shape(&vm.rows)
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
fn reads_group_only_adjacent_successes() {
    let conversation = Conversation::default()
        .turn()
        .read("a", "a.rs")
        .read("b", "b.rs")
        .call("c", "read", json!({}))
        .result("c", false, "{}")
        .read("d", "d.rs")
        .call("e", "read", json!({}));
    assert_eq!(
        rows(&conversation, SessionPhase::Running),
        [
            "reads a b",
            "c Failed",
            "d Done",
            "e Running",
            "Running: Agentor is working…",
        ]
    );
}

#[test]
fn a_group_of_reads_is_bounded() {
    let ids: Vec<_> = (0..13).map(|n| n.to_string()).collect();
    let conversation = ids
        .iter()
        .fold(Conversation::default(), |all, id| all.read(id, "a.rs"));
    let mut vm = ViewModel::default();
    vm.sync(
        Some(1),
        Some(&conversation.view(SessionPhase::Idle)),
        false,
        0.,
    );
    assert!(
        matches!(&vm.rows[..], [Row::Reads(group), Row::Tool(Status::Done, _)] if group.len() == 12)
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
    let view = Conversation::default().view(SessionPhase::Running);
    vm.sync(Some(1), Some(&view), false, 0.);
    assert!(vm.rows.iter().any(|row| matches!(row,
        Row::Subagent(Status::Running, id, label) if id == "review" && label.contains("reviewer")
    )));
}

/// A running turn and the same turn after its end differ only in what is
/// still going on: nothing moves when the turn ends or the session reopens.
#[test]
fn a_turn_keeps_its_rows_and_their_order_when_it_ends() {
    let turn = Conversation::default()
        .turn()
        .user("run it")
        .step()
        .thinking("Checking ")
        .thinking("the tree")
        .writing("План ясен.")
        .reply("План ясен.")
        .call("grep", "grep", json!({"pattern": "x"}))
        .result("grep", true, "{}")
        .step()
        .thinking("Now reading")
        .reply("")
        .read("read", "lib.rs")
        .user("guidance")
        .step()
        .writing("Готово.");
    let expected = [
        "user run it",
        "thinking Checking the tree",
        "agent План ясен.",
        "grep Done",
        "thinking Now reading",
        "read Done",
        "user guidance",
        "agent Готово.",
    ];
    let live = rows(&turn, SessionPhase::Running);
    assert_eq!(live[..8], expected);
    assert_eq!(live[8..], ["Running: Agentor is working…"]);
    let ended = turn.reply("Готово.").end(TurnOutcome::Completed);
    assert_eq!(rows(&ended, SessionPhase::Idle), expected);
}

#[test]
fn a_stopped_turn_keeps_what_was_written() {
    let conversation = Conversation::default()
        .turn()
        .user("go")
        .step()
        .writing("half")
        .call("run", "shell", json!({"script": "sleep 9"}))
        .end(TurnOutcome::Cancelled);
    assert_eq!(
        rows(&conversation, SessionPhase::Idle),
        ["user go", "agent half (partial)", "run Stopped"]
    );
}

#[test]
fn blank_text_is_not_shown() {
    let writing = Conversation::default().user("go").step().writing("   ");
    assert_eq!(
        rows(&writing, SessionPhase::Running),
        ["user go", "Running: Agentor is working…"]
    );
    assert_eq!(rows(&writing.reply("   "), SessionPhase::Idle), ["user go"]);
}

#[test]
fn projecting_again_shares_the_entries() {
    let conversation = (0..1000).fold(Conversation::default(), |all, _| all.user("message"));
    let mut view = conversation.view(SessionPhase::Idle);
    let mut vm = ViewModel::default();
    vm.sync(Some(1), Some(&view), false, 100.);
    let Row::Message(before) = vm.rows[0].clone() else {
        panic!()
    };
    view.state.revision += 1;
    vm.sync(Some(1), Some(&view), false, 100.);
    assert!(matches!(&vm.rows[0], Row::Message(entry) if Arc::ptr_eq(entry, &before)));
}

#[test]
fn a_window_hides_earlier_entries_and_keeps_identities() {
    let view = Conversation::default()
        .user("one")
        .read("first", "a.rs")
        .user("two")
        .read("second", "b.rs")
        .view(SessionPhase::Idle);
    let mut vm = ViewModel::default();
    vm.sync_window(Some(1), Some(&view), false, 100., 2);
    assert_eq!(shape(&vm.rows), ["user two", "second Done"]);
    let last = vm.rows[1].clone();
    assert!(!vm.sync_window(Some(1), Some(&view), false, 100., 1));
    assert_eq!(shape(&vm.rows), ["first Done", "user two", "second Done"]);
    assert_eq!(vm.rows[2], last);
    vm.sync_window(Some(1), Some(&view), false, 100., 99);
    assert!(vm.rows.is_empty());
}

#[test]
fn a_launched_process_shows_its_task_where_it_was_launched() {
    let conversation = Conversation::default()
        .user("run")
        .call(
            "run",
            "shell",
            json!({"script": "cargo test", "background": true}),
        )
        .outcome(ToolResultRecord {
            summary: Some(ToolSummary::Process {
                id: Some(17),
                elapsed_ms: 1,
            }),
            ..result("run", true, "{}")
        })
        .reply("Started");
    let mut view = conversation.view(SessionPhase::Idle);
    let task = |local_number, status| TaskProjection {
        id: TaskIdentity {
            service: 1,
            task_type: TaskType::Process,
            local_number,
        },
        status,
    };
    let mut vm = ViewModel::default();
    for (state, expected) in [
        (TaskState::Running, "run Running"),
        (TaskState::Failed, "run Failed"),
        (TaskState::Completed, "run Done"),
    ] {
        // Finished tasks without a launch here are not chat events.
        view.state.tasks = vec![task(3, TaskState::Completed), task(17, state)];
        vm.sync(Some(1), Some(&view), false, 0.);
        assert_eq!(shape(&vm.rows), ["user run", expected, "agent Started"]);
    }
    // After reopening, a new process may get the same number.
    view.state.opened_at = conversation.head();
    view.state.tasks = vec![task(17, TaskState::Running)];
    vm.sync(Some(1), Some(&view), false, 0.);
    let reopened = shape(&vm.rows);
    assert_eq!(reopened[1], "run Info");
    assert!(
        reopened[3].starts_with("Running: Background command"),
        "{reopened:?}"
    );
}

#[test]
fn a_question_replaces_the_working_row_and_the_queue_comes_last() {
    let phase = SessionPhase::WaitingForAnswer(Question {
        id: QuestionId(1),
        text: "Continue?".into(),
        multiple: false,
        options: vec![QuestionOption {
            id: "y".into(),
            label: "Yes".into(),
        }],
    });
    let mut vm = ViewModel::default();
    vm.activity.working = true;
    vm.activity.queued.push(QueuedMessage {
        id: crate::activity::QueueId::Input(42),
        text: "next".into(),
        images: 0,
    });
    let conversation = Conversation::default().user("Example?");
    vm.sync(Some(1), Some(&conversation.view(phase)), false, 0.);
    assert_eq!(
        shape(&vm.rows),
        [
            "user Example?",
            "question Continue?",
            "option Yes",
            "queued 1 next"
        ]
    );
    vm.sync(None, None, false, 0.);
    assert!(vm.rows.is_empty());
}

#[test]
fn work_without_a_record_is_shown_while_it_lasts() {
    let mut view = Conversation::default().view(SessionPhase::Running);
    let mut vm = ViewModel::default();
    vm.activity.waiting_permission = true;
    view.state.activity = Some(TurnActivity::Compacting);
    vm.sync(Some(1), Some(&view), false, 0.);
    assert_eq!(
        shape(&vm.rows),
        [
            "Running: Compacting context…",
            "Info: Waiting for permission"
        ]
    );
    view.state.activity = Some(TurnActivity::McpProgress {
        message: "indexing".into(),
    });
    vm.sync(Some(1), Some(&view), false, 0.);
    assert_eq!(shape(&vm.rows)[0], "Info: indexing");
}

#[test]
fn follow_only_near_bottom_or_on_switch_or_submission() {
    let view = Conversation::default().user("hi").view(SessionPhase::Idle);
    let mut vm = ViewModel::default();
    assert!(vm.sync(Some(1), None, false, 95.));
    assert!(!vm.sync(Some(1), Some(&view), false, 5.));
    assert!(vm.sync(Some(1), None, false, 4.));
    assert!(vm.sync(Some(1), None, true, 95.));
    assert!(vm.sync(Some(2), None, false, 95.));
}
