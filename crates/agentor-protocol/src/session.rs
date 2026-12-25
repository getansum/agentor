use serde::{Deserialize, Serialize};

use crate::{AnswerQuestion, Question, TaskProjection};

/// Identifies one opening of a session, including anonymous in-memory sessions.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct SessionInstanceId(pub u64);

/// Scoped to a single session instance. An answer or resume gets a new ID.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct CommandId(pub u64);

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionCommand {
    Send(String),
    SendImages { text: String, images: Vec<ImageRef> },
    UseSkill { id: String, arguments: String },
    Answer(AnswerQuestion),
    Resume,
}

/// Portable image descriptor. The project store resolves the digest, never a path from history.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ImageRef {
    /// Request-only longest edge. Never changes the stored original or its identity.
    #[serde(skip)]
    pub render_edge: Option<u32>,
    pub digest: String,
    pub mime: String,
    pub width: u32,
    pub height: u32,
}

/// Проводной вид расхода шага модели; крейт `agentor-model` здесь не нужен.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct TokenUsageWire {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cached_input_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost_microusd: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total_tokens: Option<u64>,
}

impl ImageRef {
    pub fn dimensions(&self) -> (u32, u32) {
        let longest = self.width.max(self.height);
        let Some(edge) = self.render_edge.filter(|e| *e < longest) else {
            return (self.width, self.height);
        };
        let scale = |v| {
            ((u64::from(v) * u64::from(edge) + u64::from(longest) / 2) / u64::from(longest)).max(1)
                as u32
        };
        (scale(self.width), scale(self.height))
    }
    /// Estimate only: model-specific patch multipliers and resizing vary by provider.
    pub fn estimated_tokens(&self) -> u64 {
        let (w, h) = self.dimensions();
        u64::from(w.div_ceil(32)) * u64::from(h.div_ceil(32))
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CommandResult {
    Completed {
        text: Option<String>,
        finish_reason: FinishReason,
    },
    WaitingForAnswer(Question),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FinishReason {
    Stop,
    ToolCalls,
    Length,
    ContentFilter,
    Other,
}

/// A turn's status of a session.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum SessionPhase {
    Idle,
    Running,
    WaitingForAnswer(Question),
    AnswerRecorded(Question),
    Failed,
}

/// What a session is doing now. What it has said and done is in its records:
/// a client reads both from one subscription.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionState {
    pub instance_id: SessionInstanceId,
    pub session_id: Option<String>,
    /// Instance bound to the session mailbox, absent for non-agent sessions.
    pub agent_id: Option<String>,
    /// The last record written before this instance opened the session. Work
    /// recorded after it, such as a background process, belongs to `tasks`.
    pub opened_at: crate::RecordSeq,
    /// All accepted background tasks in submission order, including terminal states.
    pub tasks: Vec<TaskProjection>,
    pub active_command: Option<CommandId>,
    pub queued_commands: Vec<CommandId>,
    /// Local to one opened session: it changes with every state change.
    pub revision: u64,
    pub phase: SessionPhase,
    pub active_tool: Option<ActiveTool>,
    /// What the running turn is busy with, when no record says it.
    pub activity: Option<TurnActivity>,
}

/// Work of a turn that leaves no record until it ends.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum TurnActivity {
    /// The older history is being summarized.
    Compacting,
    /// The latest progress message of an MCP server.
    McpProgress { message: String },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum DialogueMessage {
    User(String),
    Agent(String),
    UserMedia { text: String, images: Vec<ImageRef> },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActiveTool {
    pub id: String,
    pub name: String,
}

/// Characters of a worker's reply shown to its coordinator and kept with the
/// outcome; the full text stays in the worker's own session.
pub const REPLY_PREVIEW_CHARS: usize = 8000;

/// The beginning of a worker's reply, at most [`REPLY_PREVIEW_CHARS`] long.
pub fn reply_preview(text: &str) -> &str {
    match text.char_indices().nth(REPLY_PREVIEW_CHARS) {
        Some((boundary, _)) => &text[..boundary],
        None => text,
    }
}
