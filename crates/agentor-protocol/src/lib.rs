//! Команды клиентов, события ядра и общие типы обмена.

mod permission;
mod progress;
mod question;
mod reasoning;
mod session;
mod task;

pub use permission::{
    CommandExecution, PathAccess, PathRule, PathScope, PermissionOperation, PermissionRequest,
    PermissionRequestId, PermissionResponse,
};
pub use progress::{Progress, ToolSummary};
pub use question::{
    AnswerQuestion, InvalidAnswer, Question, QuestionAnswer, QuestionId, QuestionOption,
};
pub use reasoning::ReasoningEffort;
pub use session::ImageRef;
pub use session::{
    ActiveTool, CommandId, CommandResult, DialogueMessage, FinishReason, QueryResult,
    SessionCommand, SessionEvent, SessionEventKind, SessionInstanceId, SessionPhase, SessionQuery,
    SessionSnapshot, SessionUpdate,
};
pub use task::{TaskIdentity, TaskProjection, TaskState, TaskType};
