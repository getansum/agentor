//! Команды клиентов, события ядра и общие типы обмена.

mod action;
mod context_policy;
pub mod file_completion;
mod operator_command;
mod permission;
mod proposal;
mod question;
mod reasoning;
mod record;
mod session;
mod setting;
mod situation;
mod task;
mod tool_summary;
mod transcript;
mod view;

pub use action::{
    ExternalActionExecution, ExternalActionKind, ExternalActionStatus, WorkItemPublication,
};
pub use context_policy::{ContextPolicy, InvalidContextPolicy};
pub use operator_command::{CommandName, OperatorCommand, TrustCommand, TrustScope};
pub use permission::{
    CommandExecution, PathAccess, PathRule, PathScope, PermissionOperation, PermissionRequest,
    PermissionRequestId, PermissionResponse,
};
pub use proposal::{
    ControlMode, ModelProposal, NextModelOption, ProposalDecision, ProposalError, ProposalId,
    ProposalStatus, StaleReason,
};
pub use question::{
    AnswerQuestion, InvalidAnswer, ParseAnswerError, Question, QuestionAnswer, QuestionId,
    QuestionOption, parse_answer,
};
pub use reasoning::ReasoningEffort;
pub use record::{
    ActivatedSkill, AgentFinished, AgentSaved, AgentStarted, AgentsPayload, AttemptId,
    CaptureDelivered, CaptureQueued, CommandCancelled, CommandDispatched, CommandEdited,
    CommandQueued, CommandRemoved, CompactionCleared, CompactionInstalled, ContextPayload,
    ContinuationUsed, DialoguePayload, EffectFinished, EffectOutput, EffectPayload, EffectStarted,
    GoalChanged, GoalPayload, MemoryPayload, ModelPayload, Payload, QuestionAnswered,
    QuestionAsked, QueuePayload, QueueSaved, QueueState, Record, RecordError, RecordKind,
    RecordSeq, ReplyEdited, ResumePoint, RewindCreated, SessionRef, SessionRefWire, SettingsSaved,
    SteeringAdmitted, StepCompleted, StepStarted, TaskInterrupted, TasksPayload, TasksSaved,
    TeamPayload, TeamSaved, TextDelta, Timeline, TimelineUpdate, ToolCallRecord, ToolResultContent,
    ToolResultRecord, ToolsPayload, TurnEnded, TurnOutcome, TurnPayload, TurnStarted, UserMessage,
    WorkflowAdvanced, WorkflowClosed, WorkflowOpened, WorkflowPayload,
};
pub use session::ImageRef;
pub use session::{
    ActiveTool, CommandId, CommandResult, DialogueMessage, FinishReason, REPLY_PREVIEW_CHARS,
    SessionCommand, SessionInstanceId, SessionPhase, SessionState, TokenUsageWire, TurnActivity,
    reply_preview,
};
pub use setting::{
    SettingChanged, SettingDescriptor, SettingError, SettingForecast, SettingKey, SettingPreview,
    SettingProposal, SettingRequest, SettingState,
};
pub use situation::{
    AccessMode, ClientKind, ModelSelection, ModelSource, SessionOrigin, SessionProjection,
    SessionRole, SessionScope,
};
pub use task::{TaskIdentity, TaskProjection, TaskState, TaskType};
pub use tool_summary::ToolSummary;
pub use transcript::{
    TextState, ToolEntry, ToolOutput, ToolStatus, Transcript, TranscriptEntry, TranscriptItem,
};
pub use view::SessionView;
