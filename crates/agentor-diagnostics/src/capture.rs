use crate::{layer::current, recording::active};
use serde::Serialize;
use serde_json::{Value, json};

#[derive(Clone, Copy, Debug)]
pub enum ArtifactKind {
    Context,
    ModelRequest,
    ModelResponse,
    StreamChunk,
    AssistantMessage,
    ToolArguments,
    ToolResult,
    FileRead,
    FileBefore,
    FileAfter,
    Stdout,
    Stderr,
}

/// The closure runs only while the process records. Never pass transport credentials.
pub fn capture(kind: ArtifactKind, data: impl FnOnce() -> Vec<u8>) {
    capture_with(kind, || Some(data()));
}

pub fn capture_json(kind: ArtifactKind, value: &(impl Serialize + ?Sized)) {
    capture_with(kind, || serde_json::to_vec(value).ok());
}

fn capture_with(kind: ArtifactKind, data: impl FnOnce() -> Option<Vec<u8>>) {
    let Some(recorder) = active() else {
        return;
    };
    let Some(content) = data() else {
        recorder.lost();
        return;
    };
    let (operation, parent) = current();
    recorder.emit(
        operation,
        parent,
        "artifact",
        json!({"kind":format!("{kind:?}")}),
        Some(content),
    );
}

/// A record of the session store, as it was committed.
pub struct SessionRecord<'a> {
    pub conversation: &'a str,
    pub seq: u64,
    pub at_ms: i64,
    pub kind: &'a str,
    pub attempt: Option<&'a str>,
    pub parent_attempt: Option<&'a str>,
    pub payload: &'a Value,
}

/// Mirrors a committed record. Never waits: a record the queue cannot take is
/// counted as lost.
pub fn session_record(record: SessionRecord<'_>) {
    let Some(recorder) = active() else {
        return;
    };
    let (operation, parent) = current();
    recorder.emit(
        operation,
        parent,
        "session_record",
        json!({
            "conversation": record.conversation,
            "seq": record.seq,
            "at_ms": record.at_ms,
            "kind": record.kind,
            "attempt": record.attempt,
            "parent_attempt": record.parent_attempt,
        }),
        Some(record.payload.to_string().into_bytes()),
    );
}
