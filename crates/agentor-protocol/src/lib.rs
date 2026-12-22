//! Команды клиентов, события ядра и общие типы обмена.

mod action;
mod permission;
mod progress;
mod question;
mod reasoning;
mod record;
mod session;
mod task;

pub use action::{
    ExternalActionExecution, ExternalActionKind, ExternalActionStatus, WorkItemPublication,
};
pub use permission::{
    CommandExecution, PathAccess, PathRule, PathScope, PermissionOperation, PermissionRequest,
    PermissionRequestId, PermissionResponse,
};
pub use progress::{Progress, ToolSummary};
pub use question::{
    AnswerQuestion, InvalidAnswer, ParseAnswerError, Question, QuestionAnswer, QuestionId,
    QuestionOption, parse_answer,
};
pub use reasoning::ReasoningEffort;
pub use record::{
    AgentFinished, AgentStarted, AttemptId, CommandCancelled, CommandDispatched, CommandEdited,
    CommandQueued, CommandRemoved, CompactionCleared, CompactionInstalled, ContextPayload,
    ContextReported, ContinuationUsed, DialoguePayload, EffectFinished, EffectPayload,
    EffectStarted, GoalChanged, GoalPayload, ModelPayload, Payload, PermissionDecided,
    PermissionPayload, PermissionRequested, ProjectMemoryChanged, QuestionAnswered, QuestionAsked,
    QueuePayload, QueueState, Record, RecordError, RecordKind, RecordSeq, RecordSubscription,
    SessionRef, SessionRefWire, SettingChange, SettingsChanged, SkillsChanged, SteeringAdmitted,
    StepCompleted, TaskInterrupted, TasksPayload, TasksSaved, TeamChanged, TeamPayload, TeamSaved,
    TextDelta, TimelineNotice, TitleChanged, TitlePayload, ToolCallRecord, ToolResultContent,
    ToolResultRecord, ToolsPayload, TurnEnded, TurnOutcome, TurnPayload, TurnStarted, UserMessage,
    WorkflowChanged, WorkflowPayload,
};
pub use session::ImageRef;
pub use session::{
    ActiveTool, CommandId, CommandResult, DialogueMessage, FinishReason, QueryResult,
    SessionCommand, SessionEvent, SessionEventKind, SessionInstanceId, SessionPhase, SessionQuery,
    SessionSnapshot, SessionUpdate, TokenUsageWire,
};
pub use task::{TaskIdentity, TaskProjection, TaskState, TaskType};
