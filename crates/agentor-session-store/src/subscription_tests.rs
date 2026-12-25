use agentor_protocol::{
    DialoguePayload, Payload, RecordKind, SessionInstanceId, SessionPhase, UserMessage,
};

use super::*;

fn state(revision: u64) -> SessionState {
    SessionState {
        instance_id: SessionInstanceId(1),
        session_id: None,
        agent_id: None,
        opened_at: RecordSeq(0),
        tasks: vec![],
        active_command: None,
        queued_commands: vec![],
        revision,
        phase: SessionPhase::Idle,
        active_tool: None,
        activity: None,
    }
}

fn say(tape: &SessionTape, text: &str) {
    tape.append(
        RecordKind::UserMessage,
        None,
        None,
        &Payload::Dialogue(DialoguePayload::UserMessage(UserMessage {
            text: text.into(),
            images: vec![],
        })),
    )
    .expect("record");
}

fn text(record: &Record) -> &str {
    match &record.payload {
        Payload::Dialogue(DialoguePayload::UserMessage(message)) => &message.text,
        _ => panic!("expected a message"),
    }
}

#[tokio::test]
async fn a_subscriber_gets_the_timeline_then_records_before_the_state_that_follows_them() {
    let tape = SessionTape::in_memory().expect("tape");
    let (states, receiver) = watch::channel(state(0));
    say(&tape, "before");
    let mut updates =
        SessionSubscription::new(tape.clone(), Seq(0), receiver).expect("subscription");
    // Written between subscribing and the first delivery: not lost, not twice.
    say(&tape, "between");
    let Ok(Some(TimelineUpdate::Timeline(timeline))) = updates.recv().await else {
        panic!("expected the timeline first");
    };
    assert_eq!(
        timeline.records.iter().map(text).collect::<Vec<_>>(),
        ["before", "between"]
    );
    assert_eq!(timeline.head, RecordSeq(2));
    assert!(updates.try_recv().expect("read").is_none());

    say(&tape, "first");
    say(&tape, "second");
    states.send_replace(state(1));
    states.send_replace(state(2));
    for expected in ["first", "second"] {
        let Ok(Some(TimelineUpdate::Record(record))) = updates.recv().await else {
            panic!("expected a record");
        };
        assert_eq!(text(&record), expected);
    }
    // States between deliveries are superseded by the latest one.
    assert_eq!(
        updates.recv().await.expect("read"),
        Some(TimelineUpdate::State(Box::new(state(2))))
    );
}

#[tokio::test]
async fn a_closed_session_ends_the_subscription_after_its_last_updates() {
    let tape = SessionTape::in_memory().expect("tape");
    let (states, receiver) = watch::channel(state(0));
    let mut updates =
        SessionSubscription::new(tape.clone(), Seq(0), receiver).expect("subscription");
    updates.recv().await.expect("timeline");
    say(&tape, "last");
    states.send_replace(state(1));
    drop(states);
    assert!(matches!(
        updates.recv().await.expect("read"),
        Some(TimelineUpdate::Record(_))
    ));
    assert!(matches!(
        updates.recv().await.expect("read"),
        Some(TimelineUpdate::State(_))
    ));
    assert_eq!(updates.recv().await.expect("read"), None);
}

#[test]
fn an_unsaved_tape_refuses_what_needs_the_disk() {
    let tape = SessionTape::in_memory().expect("tape");
    assert!(!tape.is_saved());
    assert!(tape.root().is_err());
    let _owner = tape.acquire().expect("owner");
    say(&tape, "kept while open");
    assert_eq!(tape.records(Seq(0)).expect("records").len(), 1);
}
