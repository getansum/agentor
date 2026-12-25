//! Ядро: агентский цикл, цели, сессии и координация задач.

mod goal;
mod permissions;
mod questions;
mod session;
mod turn;

pub use goal::{
    CheckReplacement, CriterionProgress, CriterionStatus, Goal, GoalError, GoalId, GoalRevision,
    GoalSnapshot, GoalSource, GoalSpec, GoalStatus, GoalVerification,
};
pub use permissions::{
    CommandAllowRule, CommandInvocation, CommandInvocationError, CommandRule, ConfirmationReason,
    DeletionPolicy, DenialReason, PermissionAction, PermissionDecision, PermissionMode,
    PermissionPolicy, WorkspaceTrust,
};
pub use questions::{PendingQuestions, QuestionResolutionError};
pub use session::{
    CompactionCandidate, CompactionClearOutcome, CompactionSnapshot, ContextInputEstimate,
    ContextReport, ContextReportBudget, DialogueProjection, EnvironmentFact, InterruptedTurn,
    ProjectionError, RequestBudgetError, RestoredHistory, RestoredSession, SavedQuestion, Session,
    SessionError, SessionProgress, TeamWorkCounts, project, validate_request_budget,
};
pub use turn::{AcceptedStep, ToolOutcome, Turn, TurnEvent, TurnHost, TurnOutcome};
