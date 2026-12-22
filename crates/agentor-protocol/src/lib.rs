//! Команды клиентов, события ядра и общие типы обмена.

mod action;
mod permission;
mod progress;
mod question;
mod reasoning;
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
pub use session::ImageRef;
pub use session::{
    ActiveTool, CommandId, CommandResult, DialogueMessage, FinishReason, QueryResult,
    SessionCommand, SessionEvent, SessionEventKind, SessionInstanceId, SessionPhase, SessionQuery,
    SessionSnapshot, SessionUpdate,
};
pub use task::{TaskIdentity, TaskProjection, TaskState, TaskType};
