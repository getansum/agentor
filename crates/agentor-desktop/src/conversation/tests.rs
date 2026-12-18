use super::{Conversation, Role, Row, ViewModel};
use agentor_protocol::{
    DialogueMessage, Question, QuestionId, QuestionOption, SessionInstanceId, SessionPhase,
    SessionSnapshot,
};
use gpui::{AppContext, TestAppContext};
use gpui_component::Root;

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
fn follow_only_near_bottom_or_on_switch_or_submission() {
    let mut vm = ViewModel::default();
    assert!(vm.sync(Some(1), None, false, 95.));
    assert!(!vm.sync(Some(1), Some(snapshot()), false, 5.));
    assert!(vm.sync(Some(1), None, false, 4.));
    assert!(vm.sync(Some(1), None, true, 95.));
    assert!(vm.sync(Some(2), None, false, 95.));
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
