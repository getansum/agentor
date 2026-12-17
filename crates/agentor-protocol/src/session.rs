use serde::{Deserialize, Serialize};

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
    Answer(AnswerQuestion),
    Resume,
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
    pub messages: Vec<DialogueMessage>,
    pub partial_answer: String,
    pub active_tool: Option<ActiveTool>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum DialogueMessage {
    User(String),
    Agent(String),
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
