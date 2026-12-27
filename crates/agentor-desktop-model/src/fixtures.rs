//! Prepared conversations for the offline gallery and for tests. They are built
//! from records, so what they show goes through the same projection as a real
//! conversation.
use agentor_protocol::{
    AttemptId, DialoguePayload, FinishReason, ImageRef, ModelPayload, Payload, Record, RecordKind,
    RecordSeq, ReplyEdited, SessionInstanceId, SessionPhase, SessionRefWire, SessionState,
    SessionView, StepCompleted, StepStarted, TextDelta, ToolCallRecord, ToolResultContent,
    ToolResultRecord, ToolSummary, ToolsPayload, Transcript, TurnEnded, TurnOutcome, TurnPayload,
    TurnStarted, UserMessage,
};
use serde_json::{Value, json};

#[derive(Clone, Default)]
pub struct Conversation(Vec<Record>);

impl Conversation {
    fn add(mut self, kind: RecordKind, payload: Payload) -> Self {
        self.0.push(Record {
            session: SessionRefWire {
                conversation: "example".into(),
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

    pub fn turn(self) -> Self {
        let attempt = AttemptId(format!("turn-{}", self.0.len()));
        self.add(
            RecordKind::TurnStarted,
            Payload::Turn(TurnPayload::Started(TurnStarted::new(attempt))),
        )
    }

    pub fn end(self, outcome: TurnOutcome) -> Self {
        self.add(
            RecordKind::TurnEnded,
            Payload::Turn(TurnPayload::Ended(TurnEnded { outcome })),
        )
    }

    pub fn user(self, text: impl Into<String>) -> Self {
        self.media(text, vec![])
    }

    pub fn media(self, text: impl Into<String>, images: Vec<ImageRef>) -> Self {
        self.add(
            RecordKind::UserMessage,
            Payload::Dialogue(DialoguePayload::UserMessage(UserMessage {
                text: text.into(),
                images,
            })),
        )
    }

    pub fn step(self) -> Self {
        self.add(
            RecordKind::ModelStepStarted,
            Payload::Model(ModelPayload::StepStarted(StepStarted::default())),
        )
    }

    pub fn thinking(self, text: impl Into<String>) -> Self {
        self.add(
            RecordKind::AssistantReasoning,
            Payload::Model(ModelPayload::ReasoningDelta(TextDelta {
                text: text.into(),
            })),
        )
    }

    /// Text the model is still writing.
    pub fn writing(self, text: impl Into<String>) -> Self {
        self.add(
            RecordKind::AssistantText,
            Payload::Model(ModelPayload::TextDelta(TextDelta { text: text.into() })),
        )
    }

    /// The model finished a step with `text`.
    pub fn reply(self, text: impl Into<String>) -> Self {
        let text = text.into();
        self.add(
            RecordKind::AssistantMessage,
            Payload::Model(ModelPayload::StepCompleted(StepCompleted {
                text: (!text.is_empty()).then_some(text),
                finish_reason: FinishReason::Stop,
                usage: None,
                model: None,
            })),
        )
    }

    pub fn edited_reply(self, text: impl Into<String>) -> Self {
        self.add(
            RecordKind::ReplyEdited,
            Payload::Dialogue(DialoguePayload::ReplyEdited(ReplyEdited {
                text: text.into(),
                source: SessionRefWire {
                    conversation: "source".into(),
                    seq: RecordSeq(1),
                },
            })),
        )
    }

    pub fn call(self, id: &str, name: &str, arguments: Value) -> Self {
        self.add(
            RecordKind::ToolCall,
            Payload::Tools(ToolsPayload::Call(ToolCallRecord {
                call_id: id.into(),
                name: name.into(),
                arguments,
            })),
        )
    }

    pub fn result(self, id: &str, ok: bool, text: impl Into<String>) -> Self {
        self.outcome(result(id, ok, text))
    }

    pub fn outcome(self, result: ToolResultRecord) -> Self {
        self.add(
            RecordKind::ToolResult,
            Payload::Tools(ToolsPayload::Result(result)),
        )
    }

    /// A finished `read`.
    pub fn read(self, id: &str, path: &str) -> Self {
        let lines = json!({"lines": [{"number": 1, "text": "fn main() {}"}]});
        self.call(id, "read", json!({ "path": path }))
            .outcome(ToolResultRecord {
                summary: Some(ToolSummary::Count {
                    count: 1,
                    unit: "lines".into(),
                    partial: false,
                }),
                ..result(id, true, lines.to_string())
            })
    }

    /// The position of the latest record.
    pub fn head(&self) -> RecordSeq {
        RecordSeq(self.0.len() as u64)
    }

    /// The conversation as a session opened before it started shows it.
    pub fn view(&self, phase: SessionPhase) -> SessionView {
        SessionView {
            transcript: Transcript::opened(&self.0, RecordSeq(0)),
            state: state(phase),
        }
    }
}

pub fn result(id: &str, ok: bool, text: impl Into<String>) -> ToolResultRecord {
    ToolResultRecord {
        call_id: id.into(),
        ok,
        content: ToolResultContent::Text { text: text.into() },
        summary: None,
        diff: None,
        duration_ms: None,
        images: vec![],
    }
}

pub fn state(phase: SessionPhase) -> SessionState {
    SessionState {
        instance_id: SessionInstanceId(1),
        session_id: None,
        agent_id: None,
        opened_at: RecordSeq(0),
        tasks: vec![],
        active_command: None,
        queued_commands: vec![],
        revision: 1,
        phase,
        active_tool: None,
        activity: None,
    }
}

/// The kinds of rows a conversation shows: an earlier opening that was cut
/// off, then a finished turn with every kind of tool result, then a running
/// one. `greeting` comes first.
pub fn example(greeting: Conversation) -> SessionView {
    let interrupted = greeting
        .turn()
        .user("Check the build")
        .step()
        .writing("Starting with the manifest, then")
        .call("lost", "read", json!({"path": "README.md"}));
    let opened_at = interrupted.head();
    let summary = |id: &str, ok, text: Value, summary| ToolResultRecord {
        summary: Some(summary),
        ..result(id, ok, text.to_string())
    };
    let count = |count, unit: &str, partial| ToolSummary::Count {
        count,
        unit: unit.into(),
        partial,
    };
    let conversation = interrupted
        .turn()
        .user("The build failed, find out why")
        .step()
        .thinking("The build failed on one unresolved import; ")
        .thinking("first the manifest, then the source.")
        .reply("План ясен: смотрю манифест и источник, затем проверяю сборку.")
        .read("manifest", "Cargo.toml")
        .read("source", "src/main.rs")
        .call("check", "shell", json!({"script": "cargo check"}))
        .outcome(summary(
            "check",
            false,
            json!({"exit_code": 1, "stderr": {"text": "error: build failed"}}),
            ToolSummary::ProcessFailed {
                status: "exited".into(),
                exit_code: Some(1),
            },
        ))
        .call("edit", "edit", json!({"path": "README.md"}))
        .outcome(ToolResultRecord {
            diff: Some(
                "File: README.md\n@@ -1,2 +1,2 @@\n-Old title\n+Agentor Desktop\n Local workspace\n"
                    .into(),
            ),
            ..summary(
                "edit",
                true,
                json!({"path": "README.md", "status": "edited"}),
                ToolSummary::Changes {
                    files: 1,
                    lines: Some((1, 1)),
                },
            )
        })
        .call("grep", "grep", json!({"pattern": "main"}))
        .outcome(summary(
            "grep",
            true,
            json!({"lines": [
                {"path": "src/main.rs", "number": 5, "matched": true, "text": "fn main() {"},
                {"path": "src/main.rs", "number": 6, "matched": false, "text": "    start();"},
            ]}),
            count(1, "matches", true),
        ))
        .call("status", "git_status", json!({}))
        .result(
            "status",
            true,
            json!({"text": "? docs/guide.md\n1 .M N... 100644 100644 100644 abc def src/main.rs"})
                .to_string(),
        )
        .call("search", "web_search", json!({"query": "Rust book"}))
        .outcome(summary(
            "search",
            true,
            json!({"results": [{
                "title": "The Rust Programming Language",
                "url": "https://doc.rust-lang.org/book/",
                "snippet": "Chapters and examples",
            }]}),
            count(1, "results", false),
        ))
        .reply("The import is fixed.")
        .end(TurnOutcome::Completed)
        .turn()
        .user("Run the tests")
        .step()
        .writing("Running them now, one mom")
        .call("stopped", "shell", json!({"script": "cargo test --workspace"}))
        .end(TurnOutcome::Cancelled)
        .turn()
        .user("Only this crate")
        .step()
        .call("tests", "shell", json!({"script": "cargo test", "background": true}))
        .outcome(summary(
            "tests",
            true,
            json!({"id": 1, "status": "running"}),
            ToolSummary::Process {
                id: Some(1),
                elapsed_ms: 1,
            },
        ))
        .step()
        .thinking("Waiting for the tests.");
    let mut state = state(SessionPhase::Running);
    state.opened_at = opened_at;
    state.tasks = crate::tasks::example().tasks;
    SessionView {
        transcript: Transcript::opened(&conversation.0, opened_at),
        state,
    }
}
