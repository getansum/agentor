use crate::{layer::current, recording::active};
use serde::Serialize;
use serde_json::json;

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

/// The closure runs only while a Full recording is active. Never pass transport credentials.
pub fn capture(kind: ArtifactKind, data: impl FnOnce() -> Vec<u8>) {
    capture_with(kind, || Some(data()));
}

pub fn capture_json(kind: ArtifactKind, value: &(impl Serialize + ?Sized)) {
    capture_with(kind, || serde_json::to_vec(value).ok());
}

fn capture_with(kind: ArtifactKind, data: impl FnOnce() -> Option<Vec<u8>>) {
    let Some(recorder) = active().filter(|r| r.full) else {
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
