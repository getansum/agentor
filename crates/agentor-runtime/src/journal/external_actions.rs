use std::path::{Path, PathBuf};

use agentor_core::{GoalId, GoalRevision, Session};
use agentor_protocol::{CommandExecution, CommandId};
use agentor_storage::{PendingExternalAction, SessionId, SessionStore, StorageError};
use agentor_workspace::WorkspaceRoot;
use serde::{Deserialize, Serialize};

use super::{ExistingJournal, Journal, SessionReadError, binding};
use crate::process::{ExecOutcome, ExecTermination};

#[derive(Debug, Clone, Copy, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExternalActionKind {
    Exec,
    Shell,
    Turn,
    ContinueTurn,
    BackgroundPrompt,
    WorkflowCheck,
    Compaction,
    AgentTurn,
    WorkflowRun,
    WorkflowStep,
    WorkItemPublication,
    WorkerReconciled,
    QueuedTurn,
}

#[derive(Debug, Clone, Copy, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExternalActionExecution {
    Foreground,
    Background,
    Terminal,
}

impl From<CommandExecution> for ExternalActionExecution {
    fn from(execution: CommandExecution) -> Self {
        match execution {
            CommandExecution::Foreground => Self::Foreground,
            CommandExecution::Background => Self::Background,
            CommandExecution::Terminal => Self::Terminal,
        }
    }
}

#[derive(Debug, Clone, Copy, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum ExternalActionStatus {
    /// The intent is durable but there is no committed outcome. Since this is
    /// a read-only view, it can also mean a different client is still running it.
    OutcomeUnknown,
    /// Continuation ended without saving a new checkpoint after invoking a tool.
    EffectsUnconfirmed,
    Exited {
        exit_code: Option<i64>,
        success: bool,
    },
    Cancelled,
    TimedOut,
    Completed,
    NeedsInput,
    /// The process backend returned an error. This gives no guarantee about effects.
    Failed,
}

impl ExternalActionStatus {
    pub(crate) fn from_termination(
        termination: ExecTermination,
        exit_code: Option<i64>,
        success: bool,
    ) -> Self {
        match termination {
            ExecTermination::Exited => Self::Exited { exit_code, success },
            ExecTermination::Cancelled => Self::Cancelled,
            ExecTermination::TimedOut => Self::TimedOut,
        }
    }

    pub(crate) fn from_exec(outcome: &ExecOutcome) -> Self {
        Self::from_termination(
            outcome.termination,
            outcome
                .status
                .and_then(|status| status.code())
                .map(i64::from),
            outcome.status.is_some_and(|status| status.success()),
        )
    }
}

/// One attempt in a saved session, without program arguments, scripts, or output.
#[derive(Debug, Clone, Eq, PartialEq, Serialize)]
pub struct ExternalAction {
    pub id: i64,
    pub kind: ExternalActionKind,
    pub execution: ExternalActionExecution,
    pub executor: Option<String>,
    /// Runtime command ID, local to the runtime that accepted it.
    pub command_id: Option<u64>,
    pub tool_call_id: Option<String>,
    /// Saved question being continued, when recorded by this version.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub question_id: Option<agentor_protocol::QuestionId>,
    /// Question opened by this attempt, distinct from the question it answered.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub opened_question_id: Option<agentor_protocol::QuestionId>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent_id: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub workflow_step: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub publication: Option<WorkItemPublication>,
    pub goal: Option<(GoalId, GoalRevision)>,
    #[serde(flatten)]
    pub status: ExternalActionStatus,
    #[serde(skip)]
    pub(crate) agent_reply: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) project_check: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timeout_reason: Option<String>,
}

/// Identity of an attempted worktree publication and its proposed Undo group.
#[derive(Debug, Clone, Eq, PartialEq, Serialize, Deserialize)]
pub struct WorkItemPublication {
    pub work_item: String,
    pub change_set: String,
}

#[derive(Debug, thiserror::Error)]
pub enum ExternalActionError {
    #[error(
        "continuation blocked by journal attempt #{0}; inspect session actions before starting a new dialogue"
    )]
    ContinuationBlocked(i64),
    #[error("cannot acquire exclusive continuation ownership: {0}")]
    Lease(#[source] std::io::Error),
    #[error(
        "cannot reconcile saved worker question with the owner journal; inspect the worker checkpoint and session actions"
    )]
    WorkerQuestionMismatch,
    #[error("could not record external action intent; command was not launched")]
    IntentStorage(#[source] StorageError),
    #[error("could not encode external action intent; command was not launched")]
    IntentEncoding(#[source] serde_json::Error),
    #[error(
        "could not record external action outcome; outcome unknown, do not retry automatically"
    )]
    OutcomeStorage(#[source] StorageError),
    #[error(
        "could not encode external action outcome; outcome unknown, do not retry automatically"
    )]
    OutcomeEncoding(#[source] serde_json::Error),
}

#[derive(Serialize, Deserialize)]
struct Intent {
    // Preserve historical metadata for display only; new attempts never write it.
    #[serde(default, skip_serializing)]
    project_check: Option<serde_json::Value>,
    kind: ExternalActionKind,
    execution: ExternalActionExecution,
    executor: Option<String>,
    command_id: Option<u64>,
    tool_call_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    question_id: Option<agentor_protocol::QuestionId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    parent_id: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    workflow_step: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    publication: Option<WorkItemPublication>,
    goal: Option<(GoalId, GoalRevision)>,
}

#[derive(Clone)]
pub(crate) struct ExternalActions {
    database: PathBuf,
    workspace: PathBuf,
    root: WorkspaceRoot,
    session_id: SessionId,
    executor: Option<String>,
    command_id: Option<u64>,
    goal: Option<(GoalId, GoalRevision)>,
    parent_id: Option<i64>,
    workflow_step: Option<String>,
    publication: Option<WorkItemPublication>,
}

impl ExternalActions {
    pub(crate) fn same_diagnostic_owner(&self, other: &Self) -> bool {
        self.database == other.database
            && self.workspace == other.workspace
            && self.session_id == other.session_id
    }

    pub(crate) fn turn_reference(&self) -> Option<String> {
        let attempt = self.parent_id?;
        let mut hash = blake3::Hasher::new();
        hash.update(self.database.as_os_str().as_encoded_bytes());
        hash.update(b"\0");
        hash.update(self.session_id.as_str().as_bytes());
        Some(format!("{}/{}", hash.finalize().to_hex(), attempt))
    }

    pub(crate) fn set_goal(&mut self, id: GoalId, revision: GoalRevision) {
        self.goal = Some((id, revision));
    }

    pub(crate) fn begin_work_item_publication(
        mut self,
        publication: WorkItemPublication,
        executor: &str,
        goal: Option<(GoalId, GoalRevision)>,
    ) -> Result<ExternalActionAttempt, ExternalActionError> {
        self.publication = Some(publication);
        self.executor = Some(executor.to_owned());
        self.goal = goal;
        self.begin(
            ExternalActionKind::WorkItemPublication,
            CommandExecution::Foreground,
            None,
        )
    }
    pub(crate) fn begin_workflow(&mut self) -> Result<ExternalActionAttempt, ExternalActionError> {
        let attempt = self.begin(
            ExternalActionKind::WorkflowRun,
            CommandExecution::Foreground,
            None,
        )?;
        self.parent_id = Some(attempt.0.id());
        Ok(attempt)
    }

    pub(crate) fn begin_workflow_step(
        &self,
        step: &str,
        profile: &str,
    ) -> Result<ExternalActionAttempt, ExternalActionError> {
        let mut scope = self.clone();
        scope.workflow_step = Some(step.to_owned());
        scope.executor = Some(profile.to_owned());
        scope.begin(
            ExternalActionKind::WorkflowStep,
            CommandExecution::Background,
            None,
        )
    }
    pub(crate) fn begin_queued_turn(
        &self,
        command: CommandId,
    ) -> Result<ExternalActionAttempt, ExternalActionError> {
        let mut scope = self.clone();
        scope.command_id = Some(command.0);
        scope.begin(
            ExternalActionKind::QueuedTurn,
            CommandExecution::Background,
            None,
        )
    }
    pub(crate) fn worker_journal(&self, agent: &str) -> Result<(SessionId, PathBuf), StorageError> {
        let id = SessionStore::open(&self.database)?.worker_session(&self.session_id, agent)?;
        Ok((id, self.database.clone()))
    }
    /// Background services need not acquire the turn lock or claim its goal.
    pub(crate) fn without_goal(mut self) -> Self {
        self.goal = None;
        self
    }

    pub(crate) fn workspace_root(&self) -> &WorkspaceRoot {
        &self.root
    }

    pub(crate) fn goal_reference(&self) -> Option<(GoalId, GoalRevision)> {
        self.goal
    }

    pub(crate) fn project_owner(&self, database: &Path) -> Option<SessionId> {
        (self.workspace == Path::new(".") && self.database == database)
            .then(|| self.session_id.clone())
    }

    pub(crate) fn owner_goal(
        &self,
        root: &WorkspaceRoot,
    ) -> Result<Option<agentor_core::GoalSnapshot>, SessionReadError> {
        Journal::saved_goal(&self.database, &self.session_id, root)
    }

    pub(crate) fn actions(&self) -> Result<Vec<ExternalAction>, SessionReadError> {
        Journal::read_actions(&self.database, &self.session_id, &self.workspace)
    }

    pub(crate) fn unresolved_for_goal(
        &self,
        goal: GoalId,
    ) -> Result<Vec<ExternalAction>, SessionReadError> {
        Ok(unresolved(self.actions()?)
            .into_iter()
            .filter(|action| {
                action.goal.is_some_and(|(id, _)| id == goal)
                    && (action.status == ExternalActionStatus::EffectsUnconfirmed
                        || matches!(
                            action.kind,
                            ExternalActionKind::Exec
                                | ExternalActionKind::Shell
                                | ExternalActionKind::AgentTurn
                                | ExternalActionKind::WorkItemPublication
                                | ExternalActionKind::WorkflowCheck
                                | ExternalActionKind::WorkflowRun
                                | ExternalActionKind::WorkflowStep
                        ))
            })
            .collect())
    }

    pub(crate) fn unresolved_workers(
        &self,
        agent: &str,
        goal: Option<(GoalId, GoalRevision)>,
    ) -> Result<Vec<ExternalAction>, SessionReadError> {
        Ok(unresolved(self.actions()?)
            .into_iter()
            .filter(|action| {
                action.kind == ExternalActionKind::AgentTurn
                    && action.executor.as_deref() == Some(agent)
                    && action.goal == goal
            })
            .collect())
    }

    pub(crate) fn unanswered_worker(
        &self,
        agent: &str,
        question: agentor_protocol::QuestionId,
    ) -> Result<ExternalAction, ExternalActionError> {
        let actions = self
            .actions()
            .map_err(|_| ExternalActionError::WorkerQuestionMismatch)?;
        let actions = unresolved(actions);
        let mut matches = actions.iter().filter(|action| {
            action.kind == ExternalActionKind::AgentTurn
                && action.executor.as_deref() == Some(agent)
        });
        if let Some(action) = matches.clone().find(|action| {
            matches!(
                action.status,
                ExternalActionStatus::OutcomeUnknown | ExternalActionStatus::EffectsUnconfirmed
            )
        }) {
            return Err(ExternalActionError::ContinuationBlocked(action.id));
        }
        matches
            .find(|action| {
                action.status == ExternalActionStatus::NeedsInput
                    && action.opened_question_id == Some(question)
            })
            .cloned()
            .ok_or(ExternalActionError::WorkerQuestionMismatch)
    }

    pub(crate) fn begin_agent_continuation(
        &self,
        parent: &ExternalAction,
        question: agentor_protocol::QuestionId,
    ) -> Result<ExternalActionAttempt, ExternalActionError> {
        let mut intent = self.intent(
            ExternalActionKind::AgentTurn,
            CommandExecution::Background,
            None,
        );
        intent.executor = parent.executor.clone();
        intent.goal = parent.goal;
        intent.parent_id = Some(parent.id);
        intent.question_id = Some(question);
        self.record_intent(&intent)
    }

    pub(crate) fn reconcile_worker_question(
        &self,
        parent: &ExternalAction,
    ) -> Result<(), ExternalActionError> {
        let mut intent = self.intent(
            ExternalActionKind::WorkerReconciled,
            CommandExecution::Foreground,
            None,
        );
        intent.executor = parent.executor.clone();
        intent.goal = parent.goal;
        intent.parent_id = Some(parent.id);
        intent.question_id = parent.opened_question_id;
        self.record_intent(&intent)?
            .finish(ExternalActionStatus::Completed)
    }

    pub(crate) fn diagnostic_page(
        &self,
        attempt: i64,
        stream: &str,
        cursor: u64,
        limit: usize,
    ) -> Result<Option<(Vec<u8>, u64, bool)>, StorageError> {
        SessionStore::diagnostic_page(
            &self.database,
            &self.session_id,
            self.workspace.as_os_str().as_encoded_bytes(),
            attempt,
            stream,
            cursor,
            limit,
        )
    }

    pub(crate) fn latest_agent(
        &self,
        agent: &str,
    ) -> Result<Option<ExternalAction>, SessionReadError> {
        Ok(self.actions()?.into_iter().rev().find(|action| {
            action.kind == ExternalActionKind::AgentTurn
                && action.executor.as_deref() == Some(agent)
        }))
    }

    pub(crate) fn begin_agent(
        &self,
        agent: &str,
        call: Option<&str>,
    ) -> Result<ExternalActionAttempt, ExternalActionError> {
        let mut scope = self.clone();
        scope.executor = Some(agent.to_owned());
        scope.begin(
            ExternalActionKind::AgentTurn,
            CommandExecution::Background,
            call.map(str::to_owned),
        )
    }
    fn new(
        database: &Path,
        workspace: &WorkspaceRoot,
        session_id: &SessionId,
        session: &Session,
        executor: Option<&str>,
        command_id: Option<CommandId>,
    ) -> Self {
        Self {
            database: database.to_owned(),
            workspace: binding(database, workspace).to_owned(),
            root: workspace.clone(),
            session_id: session_id.clone(),
            executor: executor.map(str::to_owned),
            command_id: command_id.map(|id| id.0),
            // A closed goal remains visible in the dialogue, but a new turn
            // (including a queued follow-up) must not dispatch work under it.
            goal: session
                .goal()
                .filter(|goal| goal.status() == agentor_core::GoalStatus::Active)
                .map(|goal| (goal.id(), goal.revision())),
            parent_id: None,
            workflow_step: None,
            publication: None,
        }
    }

    pub(crate) fn begin_turn(
        &mut self,
        continuing: bool,
    ) -> Result<ExternalActionAttempt, ExternalActionError> {
        let kind = if continuing {
            ExternalActionKind::ContinueTurn
        } else {
            ExternalActionKind::Turn
        };
        let attempt = self.begin(kind, CommandExecution::Foreground, None)?;
        self.parent_id = Some(attempt.0.id());
        Ok(attempt)
    }

    pub(crate) fn begin_continuation(
        &mut self,
        question: agentor_protocol::QuestionId,
        checkpoint: &agentor_storage::SessionPayload,
    ) -> Result<ExternalActionAttempt, ExternalActionError> {
        let mut intent = self.intent(
            ExternalActionKind::ContinueTurn,
            CommandExecution::Foreground,
            None,
        );
        intent.question_id = Some(question);
        let intent = serde_json::to_vec(&intent).map_err(ExternalActionError::IntentEncoding)?;
        // The OS releases ownership even on process death. Never unlink this file:
        // a replacement inode could admit two owners for the same checkpoint.
        let database = self
            .database
            .canonicalize()
            .map_err(ExternalActionError::Lease)?;
        let key = blake3::hash(self.session_id.as_str().as_bytes());
        let mut path = database.into_os_string();
        path.push(format!(".{key}.continuation.lock"));
        let lease = std::fs::File::options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)
            .map_err(ExternalActionError::Lease)?;
        lease
            .try_lock()
            .map_err(|error| ExternalActionError::Lease(error.into()))?;
        let mut interrupted = None;
        let pending = SessionStore::begin_checkpoint_action(
            &self.database,
            &self.session_id,
            self.workspace.as_os_str().as_encoded_bytes(),
            &intent,
            checkpoint,
            |records| {
                for record in &records {
                    let prior: Intent = serde_json::from_slice(&record.intent)
                        .map_err(|_| StorageError::SessionUnavailable)?;
                    if prior.kind != ExternalActionKind::ContinueTurn
                        || prior.question_id.is_some_and(|id| id != question)
                    {
                        continue;
                    }
                    let status = record
                        .outcome
                        .as_deref()
                        .map(serde_json::from_slice::<ExternalActionStatus>)
                        .transpose()
                        .map_err(|_| StorageError::SessionUnavailable)?;
                    if status.is_none()
                        || matches!(
                            status,
                            Some(
                                ExternalActionStatus::OutcomeUnknown
                                    | ExternalActionStatus::EffectsUnconfirmed
                            )
                        )
                    {
                        interrupted = Some(record.id);
                    }
                }
                Ok(true)
            },
        )
        .map_err(ExternalActionError::IntentStorage)?;
        let pending = pending.ok_or(ExternalActionError::IntentStorage(
            StorageError::SessionUnavailable,
        ))?;
        self.parent_id = Some(pending.id());
        Ok(ExternalActionAttempt(
            pending,
            Some(Continuation {
                _lease: lease,
                interrupted,
            }),
        ))
    }

    pub(crate) fn queued_under(&mut self, admission: Option<i64>) {
        self.parent_id = admission;
    }

    pub(crate) fn begin(
        &self,
        kind: ExternalActionKind,
        execution: CommandExecution,
        tool_call_id: Option<String>,
    ) -> Result<ExternalActionAttempt, ExternalActionError> {
        self.record_intent(&self.intent(kind, execution, tool_call_id))
    }

    fn record_intent(&self, intent: &Intent) -> Result<ExternalActionAttempt, ExternalActionError> {
        let intent = serde_json::to_vec(intent).map_err(ExternalActionError::IntentEncoding)?;
        let pending = SessionStore::begin_external_action(
            &self.database,
            &self.session_id,
            self.workspace.as_os_str().as_encoded_bytes(),
            &intent,
        )
        .map_err(ExternalActionError::IntentStorage)?;
        Ok(ExternalActionAttempt(pending, None))
    }

    fn intent(
        &self,
        kind: ExternalActionKind,
        execution: CommandExecution,
        tool_call_id: Option<String>,
    ) -> Intent {
        Intent {
            project_check: None,
            kind,
            execution: execution.into(),
            executor: self.executor.clone(),
            command_id: self.command_id,
            tool_call_id,
            parent_id: self.parent_id,
            workflow_step: self.workflow_step.clone(),
            publication: self.publication.clone(),
            goal: self.goal,
            question_id: None,
        }
    }
}

#[derive(Serialize, Deserialize)]
struct RecordedOutcome {
    #[serde(flatten)]
    status: ExternalActionStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    reply: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    opened_question_id: Option<agentor_protocol::QuestionId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    timeout_reason: Option<String>,
}

struct Continuation {
    _lease: std::fs::File,
    interrupted: Option<i64>,
}

pub(crate) struct ExternalActionAttempt(PendingExternalAction, Option<Continuation>);

impl ExternalActionAttempt {
    pub(crate) fn interrupted(&self) -> Option<i64> {
        self.1.as_ref()?.interrupted
    }

    pub(crate) fn retain_diagnostic(
        &mut self,
        stream: &str,
        complete: bool,
        reader: impl std::io::Read,
    ) -> Result<u64, StorageError> {
        self.0.retain_diagnostic(stream, complete, reader)
    }

    pub(crate) fn id(&self) -> i64 {
        self.0.id()
    }

    /// Outcomes are observational. A failed update leaves `outcome_unknown`;
    /// it cannot undo a completed turn or its independently saved history.
    pub(crate) fn finish_turn(self, outcome: ExternalActionStatus) {
        if let Err(error) = self.finish(outcome) {
            agentor_diagnostics::warn!(event = "turn_outcome_not_recorded", error = %error);
        }
    }
    pub(crate) fn finish(self, status: ExternalActionStatus) -> Result<(), ExternalActionError> {
        self.finish_result(status, None)
    }

    pub(crate) fn finish_result(
        self,
        status: ExternalActionStatus,
        reply: Option<String>,
    ) -> Result<(), ExternalActionError> {
        self.finish_worker(status, reply, None)
    }

    pub(crate) fn finish_worker(
        self,
        status: ExternalActionStatus,
        reply: Option<String>,
        opened_question_id: Option<agentor_protocol::QuestionId>,
    ) -> Result<(), ExternalActionError> {
        self.record(status, reply, opened_question_id, None)
    }

    pub(crate) async fn persist_command(
        &mut self,
        status: ExternalActionStatus,
        reason: Option<&str>,
    ) -> Result<(), ExternalActionError> {
        for delay in [50, 200, 750] {
            match self.finish_command(status, reason) {
                Err(ExternalActionError::OutcomeStorage(error)) if error.retryable_write() => {
                    tokio::time::sleep(std::time::Duration::from_millis(delay)).await;
                }
                result => return result,
            }
        }
        self.finish_command(status, reason)
    }

    fn finish_command(
        &self,
        status: ExternalActionStatus,
        reason: Option<&str>,
    ) -> Result<(), ExternalActionError> {
        let reason = reason.filter(|_| matches!(status, ExternalActionStatus::TimedOut));
        self.record(status, None, None, reason.map(str::to_owned))
    }

    fn record(
        &self,
        status: ExternalActionStatus,
        reply: Option<String>,
        opened_question_id: Option<agentor_protocol::QuestionId>,
        timeout_reason: Option<String>,
    ) -> Result<(), ExternalActionError> {
        let outcome = serde_json::to_vec(&RecordedOutcome {
            timeout_reason,
            status,
            reply,
            opened_question_id,
        })
        .map_err(ExternalActionError::OutcomeEncoding)?;
        self.0
            .finish(&outcome)
            .map_err(ExternalActionError::OutcomeStorage)
    }
}

impl ExternalAction {
    pub(crate) fn reconciliation_hint(&self) -> &'static str {
        match self.status {
            ExternalActionStatus::NeedsInput if self.opened_question_id.is_some() => {
                "answer the exact saved worker question in the host, or reconcile and return the assignment with team_rework"
            }
            ExternalActionStatus::NeedsInput => {
                "legacy question without a proven link: compare the worker checkpoint and owner session actions before team_rework"
            }
            _ => {
                "inspect session actions and the workspace for effects; do not rerun an uncertain operation"
            }
        }
    }
}

// Only a durably successful answer can settle a question. Cancelled/failed
// answers leave the parent open. A successful answer may itself open a new
// question, which is tracked independently by its attempt ID.
fn unresolved(actions: Vec<ExternalAction>) -> Vec<ExternalAction> {
    use ExternalActionKind::AgentTurn;
    use ExternalActionStatus::{Completed, EffectsUnconfirmed, NeedsInput, OutcomeUnknown};
    let by_id: std::collections::BTreeMap<_, _> =
        actions.iter().map(|action| (action.id, action)).collect();
    let settled: std::collections::BTreeSet<_> = actions
        .iter()
        .filter_map(|child| {
            let parent = *by_id.get(&child.parent_id?)?;
            let resolution = (child.kind == AgentTurn
                && matches!(child.status, Completed | NeedsInput)
                && child.question_id.is_some())
                || (child.kind == ExternalActionKind::WorkerReconciled
                    && child.status == Completed);
            (resolution
                && parent.kind == AgentTurn
                && parent.status == NeedsInput
                && child.id > parent.id
                && child.executor.is_some()
                && child.executor == parent.executor
                && child.goal == parent.goal
                && child.question_id == parent.opened_question_id)
                .then_some(parent.id)
        })
        .collect();
    actions
        .into_iter()
        .filter(|action| {
            matches!(action.status, OutcomeUnknown | EffectsUnconfirmed)
                || action.status == NeedsInput && !settled.contains(&action.id)
        })
        .collect()
}

impl Journal {
    #[cfg(test)]
    pub(crate) fn unresolved_attempts(&self) -> Result<Vec<ExternalAction>, SessionReadError> {
        self.recovery_at_open().map(|(unresolved, _)| unresolved)
    }

    pub(crate) fn recovery_at_open(&self) -> Result<(Vec<ExternalAction>, bool), SessionReadError> {
        let actions = Self::external_actions(&self.path, &self.id, &self.root)?;
        let latest_turn_cancelled = actions
            .iter()
            .rev()
            .find(|action| {
                matches!(
                    action.kind,
                    ExternalActionKind::Turn | ExternalActionKind::ContinueTurn
                )
            })
            .is_some_and(|action| action.status == ExternalActionStatus::Cancelled);
        let unresolved = unresolved(actions)
            .into_iter()
            .filter(|action| {
                action.status != ExternalActionStatus::NeedsInput
                    || action.kind == ExternalActionKind::AgentTurn
            })
            .collect();
        Ok((unresolved, latest_turn_cancelled))
    }

    pub(crate) fn operation_scope(&self) -> ExternalActions {
        Self::operation_scope_at(&self.path, &self.id, &self.root)
    }

    pub(crate) fn operation_scope_at(
        database: &Path,
        session: &SessionId,
        root: &WorkspaceRoot,
    ) -> ExternalActions {
        ExternalActions {
            database: database.to_owned(),
            workspace: binding(database, root).to_owned(),
            root: root.clone(),
            session_id: session.clone(),
            executor: None,
            command_id: None,
            goal: None,
            parent_id: None,
            workflow_step: None,
            publication: None,
        }
    }

    pub(crate) fn action_scope(
        &self,
        session: &Session,
        executor: Option<&str>,
        command_id: Option<CommandId>,
    ) -> ExternalActions {
        ExternalActions::new(
            &self.path, &self.root, &self.id, session, executor, command_id,
        )
    }

    /// Reads attempts for this exact workspace and session without changing the
    /// journal. A missing session snapshot is allowed. Never relaunches work.
    pub fn external_actions(
        path: &Path,
        id: &SessionId,
        root: &WorkspaceRoot,
    ) -> Result<Vec<ExternalAction>, SessionReadError> {
        Self::read_actions(path, id, binding(path, root))
    }

    fn read_actions(
        path: &Path,
        id: &SessionId,
        workspace: &Path,
    ) -> Result<Vec<ExternalAction>, SessionReadError> {
        Self::decode_external_actions(SessionStore::external_actions_existing(
            path,
            id,
            workspace.as_os_str().as_encoded_bytes(),
        )?)
    }

    pub(super) fn has_unresolved_saved_actions(
        records: Vec<agentor_storage::ExternalActionRecord>,
    ) -> Result<bool, SessionReadError> {
        Ok(!unresolved(Self::decode_external_actions(records)?).is_empty())
    }

    fn decode_external_actions(
        records: Vec<agentor_storage::ExternalActionRecord>,
    ) -> Result<Vec<ExternalAction>, SessionReadError> {
        records
            .into_iter()
            .map(|record| {
                let intent: Intent = serde_json::from_slice(&record.intent)
                    .map_err(|_| SessionReadError::InvalidExternalAction)?;
                let outcome: RecordedOutcome = record.outcome.as_ref().map_or(
                    Ok(RecordedOutcome {
                        status: ExternalActionStatus::OutcomeUnknown,
                        reply: None,
                        opened_question_id: None,
                        timeout_reason: None,
                    }),
                    |outcome| {
                        serde_json::from_slice(outcome)
                            .map_err(|_| SessionReadError::InvalidExternalAction)
                    },
                )?;
                Ok(ExternalAction {
                    project_check: intent.project_check,
                    timeout_reason: outcome.timeout_reason,
                    id: record.id,
                    kind: intent.kind,
                    execution: intent.execution,
                    executor: intent.executor,
                    command_id: intent.command_id,
                    tool_call_id: intent.tool_call_id,
                    question_id: intent.question_id,
                    opened_question_id: outcome.opened_question_id,
                    parent_id: intent.parent_id,
                    workflow_step: intent.workflow_step,
                    publication: intent.publication,
                    goal: intent.goal,
                    status: outcome.status,
                    agent_reply: outcome.reply,
                })
            })
            .collect()
    }
}

impl ExistingJournal {
    pub(crate) fn action_scope(
        &self,
        session: &Session,
        executor: Option<&str>,
        command_id: Option<CommandId>,
    ) -> ExternalActions {
        ExternalActions::new(
            &self.path, &self.root, &self.id, session, executor, command_id,
        )
    }
}

#[cfg(all(test, any(windows, target_os = "linux", target_os = "macos")))]
mod tests;
