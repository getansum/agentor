use super::*;
use crate::{
    FinishReason, RecordKind, ReplyEdited, SessionRefWire, StepCompleted, StepStarted, TextDelta,
    ToolCallRecord, ToolResultRecord, TurnEnded, TurnOutcome, TurnStarted, UserMessage,
};

struct Tape(Vec<Record>);

impl Tape {
    fn new() -> Self {
        Self(Vec::new())
    }

    fn add(mut self, kind: RecordKind, payload: Payload) -> Self {
        self.0.push(Record {
            session: SessionRefWire {
                conversation: "c".into(),
                seq: RecordSeq(self.0.len() as u64 + 1),
            },
            at_ms: 0,
            kind,
            attempt: None,
            parent_attempt: None,
            payload,
        });
        self
    }

    fn started(self) -> Self {
        self.add(
            RecordKind::TurnStarted,
            Payload::Turn(TurnPayload::Started(TurnStarted::new(AttemptId(
                "turn".into(),
            )))),
        )
    }

    fn ended(self, outcome: TurnOutcome) -> Self {
        self.add(
            RecordKind::TurnEnded,
            Payload::Turn(TurnPayload::Ended(TurnEnded { outcome })),
        )
    }

    fn user(self, text: &str) -> Self {
        self.add(
            RecordKind::UserMessage,
            Payload::Dialogue(DialoguePayload::UserMessage(UserMessage {
                text: text.into(),
                images: vec![],
            })),
        )
    }

    fn step(self) -> Self {
        self.add(
            RecordKind::ModelStepStarted,
            Payload::Model(ModelPayload::StepStarted(StepStarted::default())),
        )
    }

    fn text(self, text: &str) -> Self {
        self.add(
            RecordKind::AssistantText,
            Payload::Model(ModelPayload::TextDelta(TextDelta { text: text.into() })),
        )
    }

    fn reasoning(self, text: &str) -> Self {
        self.add(
            RecordKind::AssistantReasoning,
            Payload::Model(ModelPayload::ReasoningDelta(TextDelta {
                text: text.into(),
            })),
        )
    }

    fn accepted(self, text: Option<&str>) -> Self {
        self.add(
            RecordKind::AssistantMessage,
            Payload::Model(ModelPayload::StepCompleted(StepCompleted {
                text: text.map(Into::into),
                finish_reason: FinishReason::Stop,
                usage: None,
                model: None,
            })),
        )
    }

    fn call(self, id: &str) -> Self {
        self.add(
            RecordKind::ToolCall,
            Payload::Tools(ToolsPayload::Call(ToolCallRecord {
                call_id: id.into(),
                name: "read".into(),
                arguments: serde_json::json!({"path": id}),
            })),
        )
    }

    fn result(self, id: &str, ok: bool) -> Self {
        self.add(
            RecordKind::ToolResult,
            Payload::Tools(ToolsPayload::Result(ToolResultRecord {
                call_id: id.into(),
                ok,
                content: ToolResultContent::Text { text: "{}".into() },
                summary: None,
                diff: None,
                duration_ms: None,
                images: vec![],
            })),
        )
    }
}

fn shape(transcript: &Transcript) -> Vec<String> {
    transcript
        .entries()
        .iter()
        .map(|entry| match &entry.item {
            TranscriptItem::User { text, .. } => format!("user {text}"),
            TranscriptItem::Agent { text, state, .. } => format!("agent {text} {state:?}"),
            TranscriptItem::Reasoning { text, running } => format!("thinking {text} {running}"),
            TranscriptItem::Tool(tool) => format!("tool {} {:?}", tool.call_id, tool.status),
            TranscriptItem::Compacted => "compacted".into(),
        })
        .collect()
}

#[test]
fn live_and_reopened_transcripts_are_the_same() {
    let tape = Tape::new()
        .started()
        .user("Prompt")
        .step()
        .reasoning("plan")
        .text("Check")
        .text("ing")
        .accepted(Some("Checking"))
        .call("a")
        .call("b")
        .result("a", true)
        .result("b", false)
        .step()
        .text("Done")
        .accepted(Some("Done"))
        .ended(TurnOutcome::Completed);
    let mut live = Transcript::default();
    for record in &tape.0 {
        live.apply(record);
    }
    assert_eq!(live, Transcript::saved(&tape.0));
    assert_eq!(
        shape(&live),
        [
            "user Prompt",
            "thinking plan false",
            "agent Checking Complete",
            "tool a Done",
            "tool b Failed",
            "agent Done Complete",
        ]
    );
    // The entry keeps its identity while it grows and names its last record.
    let reply = &live.entries()[2];
    assert_eq!((reply.seq, reply.last), (RecordSeq(5), RecordSeq(7)));
    assert_eq!(live.last_reply(), Some("Done"));
    assert_eq!(live.messages().len(), 3);
}

#[test]
fn a_saved_edit_has_its_own_completed_assistant_entry() {
    let tape = Tape::new().user("Prompt").add(
        RecordKind::ReplyEdited,
        Payload::Dialogue(DialoguePayload::ReplyEdited(ReplyEdited {
            text: "edited\nanswer".into(),
            source: SessionRefWire {
                conversation: "source".into(),
                seq: RecordSeq(10),
            },
        })),
    );
    let opened = Transcript::opened(&tape.0, RecordSeq(2));
    assert_eq!(opened, Transcript::saved(&tape.0));
    assert_eq!(opened.streaming(), None);
    assert_eq!(opened.last_reply(), Some("edited\nanswer"));
    assert!(
        matches!(opened.messages().as_slice(), [DialogueMessage::User(_), DialogueMessage::Agent(text)] if text == "edited\nanswer")
    );
    assert!(matches!(
        opened.entries().last().unwrap().as_ref(),
        TranscriptEntry {
            seq: RecordSeq(2),
            last: RecordSeq(2),
            item: TranscriptItem::Agent {
                state: TextState::Complete,
                edited_by_user: true,
                ..
            },
        }
    ));
}

#[test]
fn an_unfinished_step_stays_visible_outside_the_dialogue() {
    let tape = Tape::new()
        .started()
        .user("Prompt")
        .step()
        .text("half")
        .call("a");
    let running = Transcript::opened(&tape.0, RecordSeq(0));
    assert_eq!(running.streaming_text(), "half");
    assert_eq!(shape(&running)[2], "tool a Running");
    let reopened = Transcript::saved(&tape.0);
    assert_eq!(
        shape(&reopened)[1..],
        ["agent half Partial", "tool a Unknown"]
    );
    let stopped = Transcript::saved(&tape.ended(TurnOutcome::Cancelled).0);
    assert_eq!(
        shape(&stopped)[1..],
        ["agent half Partial", "tool a Stopped"]
    );
    assert_eq!(stopped.messages().len(), 1);
}

#[test]
fn only_work_from_before_the_opening_has_no_known_outcome() {
    let tape = Tape::new().started().call("old").started().call("new");
    assert_eq!(
        shape(&Transcript::opened(&tape.0, RecordSeq(2))),
        ["tool old Unknown", "tool new Running"]
    );
}

#[test]
fn a_later_turn_does_not_rewrite_the_one_its_process_never_ended() {
    let tape = Tape::new().started().call("lost").text("half");
    let opened_at = RecordSeq(tape.0.len() as u64);
    let tape = tape.started().text("whole").ended(TurnOutcome::Completed);
    let live = Transcript::opened(&tape.0, opened_at);
    assert_eq!(
        shape(&live)[..2],
        ["tool lost Unknown", "agent half Partial"]
    );
    assert_eq!(live, Transcript::saved(&tape.0));
}

#[test]
fn a_result_belongs_to_the_latest_open_call_with_its_id() {
    let tape = Tape::new()
        .call("same")
        .result("same", true)
        .call("same")
        .result("same", false)
        .result("same", true);
    assert_eq!(
        shape(&Transcript::saved(&tape.0)),
        ["tool same Done", "tool same Failed"]
    );
}

#[test]
fn overlapping_batches_are_applied_once() {
    let tape = Tape::new().user("one").user("two");
    let mut transcript = Transcript::saved(&tape.0[..1]);
    let before = transcript.clone();
    transcript.apply(&tape.0[0]);
    assert!(transcript.same_entries(&before));
    for record in &tape.0 {
        transcript.apply(record);
    }
    assert_eq!(shape(&transcript), ["user one", "user two"]);
}
