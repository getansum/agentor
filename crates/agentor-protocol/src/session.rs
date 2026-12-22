use serde::{Deserialize, Serialize};
use std::sync::Arc;

use crate::{AnswerQuestion, Question, TaskProjection, TaskType};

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

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionQuery {
    Snapshot,
    Phase,
    /// Tasks in submission order, across all families when the filter is absent.
    Tasks(Option<TaskType>),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QueryResult {
    Snapshot(Box<SessionSnapshot>),
    Phase(SessionPhase),
    Tasks(Vec<TaskProjection>),
}

/// First delivery and recovery after event loss are full snapshots.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionUpdate {
    Snapshot(SessionSnapshot),
    Event(SessionEvent),
}

/// A turn's status in a session snapshot.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum SessionPhase {
    Idle,
    Running,
    WaitingForAnswer(Question),
    AnswerRecorded(Question),
    Failed,
}

/// The current dialogue projection. `revision` also labels live events;
/// revisions are local to one opened session and are not persisted.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionSnapshot {
    pub instance_id: SessionInstanceId,
    pub session_id: Option<String>,
    /// Instance bound to the session mailbox, absent for non-agent sessions.
    pub agent_id: Option<String>,
    /// All accepted background tasks in submission order, including terminal states.
    pub tasks: Vec<TaskProjection>,
    pub active_command: Option<CommandId>,
    pub queued_commands: Vec<CommandId>,
    pub revision: u64,
    pub phase: SessionPhase,
    /// Committed dialogue, shared by snapshots until its contents change.
    pub messages: Arc<Vec<DialogueMessage>>,
    pub partial_answer: String,
    pub active_tool: Option<ActiveTool>,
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

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionEvent {
    pub instance_id: SessionInstanceId,
    pub session_id: Option<String>,
    pub agent_id: Option<String>,
    pub command_id: Option<CommandId>,
    pub revision: u64,
    pub kind: SessionEventKind,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum SessionEventKind {
    TaskUpdated(TaskProjection),
    Queued,
    Started,
    /// Queued guidance and the preceding model steps entered the dialogue.
    SteeringAdmitted,
    TextDelta(String),
    ToolStarted(ActiveTool),
    ToolFinished {
        id: String,
        ok: bool,
    },
    QuestionAsked(Question),
    QuestionAnswered,
    GoalChanged,
    TeamCreated,
    /// An explicit installation or removal of a compaction summary was saved.
    /// Automatic compaction during a turn is covered by the turn's checkpoint events.
    CompactionChanged,
    Completed,
    Cancelled,
    Failed,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn shared_dialogue_keeps_the_snapshot_wire_shape() {
        let legacy = json!({
            "instance_id": 1,
            "session_id": "saved",
            "agent_id": null,
            "tasks": [],
            "active_command": null,
            "queued_commands": [],
            "revision": 12,
            "phase": "Running",
            "messages": [{"User": "Question"}, {"Agent": "Answer"}],
            "partial_answer": "…",
            "active_tool": null
        });
        let snapshot: SessionSnapshot = serde_json::from_value(legacy.clone()).unwrap();
        assert!(Arc::ptr_eq(&snapshot.clone().messages, &snapshot.messages));
        assert_eq!(serde_json::to_value(snapshot).unwrap(), legacy);
    }
}
