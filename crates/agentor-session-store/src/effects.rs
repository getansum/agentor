//! Attempts of one conversation: its turns and every external effect a turn
//! or the team starts — commands, workflow runs, delegated worker turns, work
//! item publications.
//!
//! The intent is recorded on the conversation's tape before the launch; the
//! outcome is a separate record. A missing outcome means "outcome unknown",
//! not "the action never ran". One record carries the whole intent
//! (`effect_started`, for a turn `turn_started`) and one the whole outcome
//! (`effect_finished`, `turn_ended`), so the attempts of a conversation are a
//! fold of its tape and nothing else. A worker turn also writes
//! `agent_started`/`agent_finished` for clients that list sub-agents.
//!
//! An unfinished worker turn takes its outcome from the worker's own tape
//! ([`agentor_core::InterruptedTurn`]). Retained output streams are objects of
//! the environment referenced by `effect_output` records.

use std::{
    collections::{BTreeMap, BTreeSet},
    io::Read,
};

use agentor_core::{GoalId, GoalRevision, GoalSnapshot, GoalStatus, InterruptedTurn, Session};
use agentor_protocol::{
    AgentFinished, AgentStarted, AgentsPayload, AttemptId, CommandExecution, CommandId,
    EffectFinished, EffectOutput, EffectPayload, EffectStarted, Payload, QuestionId, Record,
    RecordKind, RecordSeq, TurnEnded, TurnOutcome, TurnPayload, TurnStarted,
};
use agentor_storage::{ConversationLock, ObjectId, Seq};
use agentor_workspace::WorkspaceRoot;
use serde::Serialize;

use crate::tape::{SessionTape, TapeEntry, TapeError};

pub use agentor_protocol::{
    ExternalActionExecution, ExternalActionKind, ExternalActionStatus, WorkItemPublication,
};

/// The number of an attempt within its conversation: the position of its
/// first record, so later attempts have greater numbers. It is what the model
/// and the operator name an attempt by, and what goal evidence refers to.
pub type AttemptNumber = i64;

/// A retained stream stops growing at this size and is marked incomplete.
const MAX_STREAM_BYTES: u64 = 128 * 1024 * 1024;

#[derive(Debug, thiserror::Error)]
pub enum ExternalActionError {
    #[error(
        "continuation blocked by attempt #{0}; inspect session actions before starting a new dialogue"
    )]
    ContinuationBlocked(AttemptNumber),
    #[error("the saved question changed; it can no longer be continued")]
    QuestionChanged,
    #[error(
        "cannot reconcile saved worker question with the owner conversation; inspect the worker checkpoint and session actions"
    )]
    WorkerQuestionMismatch,
    #[error("could not record external action intent; command was not launched")]
    Intent(#[source] TapeError),
    #[error(
        "could not record external action outcome; outcome unknown, do not retry automatically"
    )]
    Outcome(#[source] TapeError),
    #[error("could not read external actions from the conversation tape")]
    Read(#[source] TapeError),
}

/// One attempt of a conversation, without program arguments, scripts or
/// output. Folded from the records [`ExternalActions`] writes.
#[derive(Debug, Clone, Eq, PartialEq, Serialize)]
pub struct ExternalAction {
    /// Identity of the attempt across conversations; other attempts name it
    /// as their parent.
    #[serde(rename = "attempt")]
    pub id: AttemptId,
    /// Position of the attempt's first record: the order of attempts and the
    /// attempt's number, which is the `id` operators and the model use.
    #[serde(rename = "id")]
    pub seq: RecordSeq,
    pub kind: ExternalActionKind,
    pub execution: ExternalActionExecution,
    /// The worker instance or workflow profile the attempt runs as.
    pub executor: Option<String>,
    /// Runtime command ID, local to the runtime that accepted it.
    pub command_id: Option<u64>,
    pub tool_call_id: Option<String>,
    /// Saved question being continued, when the attempt answers one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub question_id: Option<QuestionId>,
    /// Question opened by this attempt, distinct from the question it answered.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub opened_question_id: Option<QuestionId>,
    #[serde(rename = "parent_attempt", skip_serializing_if = "Option::is_none")]
    pub parent_id: Option<AttemptId>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub workflow_step: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub publication: Option<WorkItemPublication>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub goal: Option<(GoalId, GoalRevision)>,
    #[serde(flatten)]
    pub status: ExternalActionStatus,
    /// Preview of the worker's reply, for the coordinator's status view.
    #[serde(skip)]
    pub agent_reply: Option<String>,
    /// Size of the reply retained in full, when the preview is only its beginning.
    #[serde(skip)]
    pub reply_bytes: Option<u64>,
    /// The worker's conversation in the environment.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub conversation: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timeout_reason: Option<String>,
}

/// The attempts as an operator reads them: each is addressed by its number
/// (`id`) and names its parent by number (`parent_id`), as the model's and
/// the console's commands do.
pub fn listing(actions: &[ExternalAction]) -> serde_json::Result<Vec<serde_json::Value>> {
    actions
        .iter()
        .map(|action| {
            let mut entry = serde_json::to_value(action)?;
            if let Some(fields) = entry.as_object_mut()
                && fields.remove("parent_attempt").is_some()
            {
                let parent = actions
                    .iter()
                    .find(|parent| Some(&parent.id) == action.parent_id.as_ref())
                    .map(ExternalAction::number);
                fields.insert("parent_id".into(), parent.into());
            }
            Ok(entry)
        })
        .collect()
}

impl ExternalAction {
    /// The attempt's number within its conversation.
    pub fn number(&self) -> AttemptNumber {
        self.seq.0.cast_signed()
    }

    pub fn reconciliation_hint(&self) -> &'static str {
        match self.status {
            ExternalActionStatus::NeedsInput if self.opened_question_id.is_some() => {
                "answer the exact saved worker question in the host, or reconcile and return the assignment with team_rework"
            }
            ExternalActionStatus::NeedsInput => {
                "question without a proven link: compare the worker checkpoint and owner session actions before team_rework"
            }
            _ => {
                "inspect session actions and the workspace for effects; do not rerun an uncertain operation"
            }
        }
    }

    fn is_turn(&self) -> bool {
        matches!(
            self.kind,
            ExternalActionKind::Turn | ExternalActionKind::ContinueTurn
        )
    }
}

/// The operation scope of one conversation: records attempts on its tape and
/// folds them back. A clone shares the tape; the scope's own fields say who
/// starts the next attempt and under which attempt and goal. A closed goal
/// remains visible in the dialogue, but a new turn (including a queued
/// follow-up) must not dispatch work under it, so the goal is set per scope.
#[derive(Clone)]
pub struct ExternalActions {
    tape: SessionTape,
    goal: Option<(GoalId, GoalRevision)>,
    executor: Option<String>,
    command: Option<u64>,
    /// The attempt new attempts of this scope are started under: the turn.
    parent: Option<AttemptId>,
}

/// The receipt of one recorded intent. Dropping it leaves the attempt without
/// an outcome ("outcome unknown"); finishing writes the outcome.
#[derive(Clone)]
pub struct ExternalActionAttempt {
    scope: ExternalActions,
    action: ExternalAction,
    /// An earlier continuation of the same question without a settled outcome.
    interrupted: Option<AttemptNumber>,
}

/// What an opened conversation left to review.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Recovery {
    /// Attempts without a settled outcome. They are not live tasks and may
    /// still be running in another process.
    pub unsettled: Vec<ExternalAction>,
    pub latest_turn_cancelled: bool,
}

impl ExternalActions {
    /// A scope without an executor, a command or a goal.
    pub fn new(tape: SessionTape) -> Self {
        Self {
            tape,
            goal: None,
            executor: None,
            command: None,
            parent: None,
        }
    }

    /// The scope of a turn of `session`: its attempts are attributed to the
    /// session's active goal, `executor` and the runtime command.
    pub fn for_session(
        tape: SessionTape,
        session: &Session,
        executor: Option<&str>,
        command: Option<CommandId>,
    ) -> Self {
        Self {
            tape,
            goal: session
                .goal()
                .filter(|goal| goal.status() == GoalStatus::Active)
                .map(|goal| (goal.id(), goal.revision())),
            executor: executor.map(str::to_owned),
            command: command.map(|id| id.0),
            parent: None,
        }
    }

    /// The conversation's tape.
    pub fn tape(&self) -> &SessionTape {
        &self.tape
    }

    /// Whether both scopes record on the same conversation.
    pub fn same_owner(&self, other: &Self) -> bool {
        self.tape == other.tape
    }

    /// A reference to the turn this scope runs under that is unique across
    /// conversations, for systems that key their own data by turn.
    pub fn turn_reference(&self) -> Option<String> {
        let attempt = self.parent.as_ref()?;
        Some(format!(
            "{}/{}",
            self.tape.conversation_id(),
            attempt.as_str()
        ))
    }

    pub fn goal_reference(&self) -> Option<(GoalId, GoalRevision)> {
        self.goal
    }

    pub fn set_goal(&mut self, id: GoalId, revision: GoalRevision) {
        self.goal = Some((id, revision));
    }

    /// Background services need not claim the owner's goal.
    pub fn without_goal(mut self) -> Self {
        self.goal = None;
        self
    }

    /// Attempts started from this scope are recorded under `admission`: the
    /// queued command that admitted the turn.
    pub fn queued_under(&mut self, admission: Option<AttemptId>) {
        self.parent = admission;
    }

    /// The conversation's saved goal, read from its tape.
    pub fn owner_goal(&self) -> Result<Option<GoalSnapshot>, TapeError> {
        self.tape.goal()
    }

    /// Whether the conversation is bound to `root` as its working root: only
    /// such a conversation owns project data (coding records, Undo history)
    /// of this checkout.
    pub fn project_owner(&self, root: &WorkspaceRoot) -> Result<bool, TapeError> {
        Ok(self
            .tape
            .project_root()?
            .is_some_and(|bound| bound == *root))
    }

    /// All attempts of the conversation, in tape order. An unfinished worker
    /// turn takes its outcome from the worker's tape when it is that worker's
    /// latest turn; otherwise the outcome stays unknown.
    pub fn actions(&self) -> Result<Vec<ExternalAction>, ExternalActionError> {
        let records = self
            .tape
            .records(Seq(0))
            .map_err(ExternalActionError::Read)?;
        let mut entries = fold(&records);
        let mut latest = BTreeMap::new();
        for (at, entry) in entries.iter().enumerate() {
            if entry.action.kind == ExternalActionKind::AgentTurn {
                latest.insert(entry.action.executor.clone(), at);
            }
        }
        for (at, entry) in entries.iter_mut().enumerate() {
            if !entry.finished
                && entry.action.kind == ExternalActionKind::AgentTurn
                && latest.get(&entry.action.executor) == Some(&at)
            {
                entry.action.status = self.derive(&mut entry.action);
            }
        }
        Ok(entries.into_iter().map(|entry| entry.action).collect())
    }

    /// Every attempt in tape order, each with whether it still waits for an
    /// outcome, an answer or a reconciliation.
    pub fn reviewed(&self) -> Result<Vec<(ExternalAction, bool)>, ExternalActionError> {
        let actions = self.actions()?;
        let open: BTreeSet<String> = unresolved(actions.clone())
            .into_iter()
            .map(|action| action.id.0)
            .collect();
        Ok(actions
            .into_iter()
            .map(|action| {
                let unresolved = open.contains(action.id.as_str());
                (action, unresolved)
            })
            .collect())
    }

    /// What a client that opened the conversation at `opened` has to review:
    /// the attempts recorded by then without a settled outcome, and whether
    /// the latest turn of that time was cancelled. A turn waiting for the
    /// user's answer is not an uncertainty.
    pub fn recovery(&self, opened: Seq) -> Result<Recovery, ExternalActionError> {
        let mut actions = self.actions()?;
        actions.retain(|action| action.number() <= opened.0.cast_signed());
        let latest_turn_cancelled = actions
            .iter()
            .rev()
            .find(|action| action.is_turn())
            .is_some_and(|action| action.status == ExternalActionStatus::Cancelled);
        let unresolved = unresolved(actions)
            .into_iter()
            .filter(|action| {
                action.status != ExternalActionStatus::NeedsInput
                    || action.kind == ExternalActionKind::AgentTurn
            })
            .collect();
        Ok(Recovery {
            unsettled: unresolved,
            latest_turn_cancelled,
        })
    }

    /// Whether any attempt still waits for an outcome, an answer or a
    /// reconciliation.
    pub fn has_unresolved(&self) -> Result<bool, ExternalActionError> {
        Ok(!unresolved(self.actions()?).is_empty())
    }

    pub fn unresolved_for_goal(
        &self,
        goal: GoalId,
    ) -> Result<Vec<ExternalAction>, ExternalActionError> {
        Ok(unresolved(self.actions()?)
            .into_iter()
            .filter(|action| {
                action.goal.is_some_and(|(id, _)| id == goal)
                    && (action.status == ExternalActionStatus::EffectsUnconfirmed
                        || matches!(
                            action.kind,
                            ExternalActionKind::Exec
                                | ExternalActionKind::Shell
                                | ExternalActionKind::WorkflowMcpCall
                                | ExternalActionKind::AgentTurn
                                | ExternalActionKind::WorkItemPublication
                                | ExternalActionKind::WorkflowCheck
                                | ExternalActionKind::WorkflowRun
                                | ExternalActionKind::WorkflowStep
                        ))
            })
            .collect())
    }

    pub fn unresolved_workers(
        &self,
        agent: &str,
        goal: Option<(GoalId, GoalRevision)>,
    ) -> Result<Vec<ExternalAction>, ExternalActionError> {
        Ok(unresolved(self.actions()?)
            .into_iter()
            .filter(|action| {
                action.kind == ExternalActionKind::AgentTurn
                    && action.executor.as_deref() == Some(agent)
                    && action.goal == goal
            })
            .collect())
    }

    /// The attempt that opened `question` for `agent`, unless an earlier
    /// attempt of the worker has an unknown outcome.
    pub fn unanswered_worker(
        &self,
        agent: &str,
        question: QuestionId,
    ) -> Result<ExternalAction, ExternalActionError> {
        let actions = unresolved(self.actions()?);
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
            return Err(ExternalActionError::ContinuationBlocked(action.number()));
        }
        matches
            .find(|action| {
                action.status == ExternalActionStatus::NeedsInput
                    && action.opened_question_id == Some(question)
            })
            .cloned()
            .ok_or(ExternalActionError::WorkerQuestionMismatch)
    }

    /// The latest worker turn of `agent`.
    pub fn latest_agent(&self, agent: &str) -> Result<Option<ExternalAction>, ExternalActionError> {
        Ok(self.actions()?.into_iter().rev().find(|action| {
            action.kind == ExternalActionKind::AgentTurn
                && action.executor.as_deref() == Some(agent)
        }))
    }

    /// The conversation of `agent` as the owner recorded it, if the worker
    /// was ever started from this conversation.
    pub fn worker_conversation(&self, agent: &str) -> Result<Option<String>, ExternalActionError> {
        Ok(self
            .latest_agent(agent)?
            .and_then(|action| action.conversation))
    }

    /// Whether `agent` was ever started from this conversation: reopening
    /// its session rejoins the team instead of adding a duplicate member.
    pub fn knows_worker(&self, agent: &str) -> Result<bool, ExternalActionError> {
        Ok(self.latest_agent(agent)?.is_some())
    }

    /// The worker's unanswered question, read from the worker's own tape.
    /// `None` when the worker was never recorded, its conversation is gone,
    /// or it has no open question.
    pub fn worker_question(
        &self,
        agent: &str,
    ) -> Result<Option<agentor_protocol::Question>, ExternalActionError> {
        let Some(conversation) = self.worker_conversation(agent)? else {
            return Ok(None);
        };
        let Some(tape) = self
            .tape
            .tape_for(&conversation)
            .map_err(ExternalActionError::Read)?
        else {
            return Ok(None);
        };
        tape.restore()
            .map(|restored| restored.open_question().cloned())
            .map_err(ExternalActionError::Read)
    }

    /// One page of a retained output stream of the attempt numbered
    /// `attempt`: the bytes, the stream's size and whether it was retained
    /// whole. `None` when this conversation retained no such stream.
    pub fn diagnostic_page(
        &self,
        attempt: AttemptNumber,
        stream: &str,
        offset: u64,
        limit: usize,
    ) -> Result<Option<(Vec<u8>, u64, bool)>, TapeError> {
        let records = self.tape.records(Seq(0))?;
        let Some(id) = records
            .iter()
            .find(|record| record.session.seq.0.cast_signed() == attempt)
            .and_then(|record| record.attempt.clone())
        else {
            return Ok(None);
        };
        let Some(output) = records
            .iter()
            .rev()
            .find_map(|record| match &record.payload {
                Payload::Effect(EffectPayload::Output(output))
                    if output.attempt == id && output.stream == stream =>
                {
                    Some(output)
                }
                _ => None,
            })
        else {
            return Ok(None);
        };
        if offset > output.bytes {
            return Err(TapeError::Unavailable(
                "diagnostic cursor is past the end of the stream".into(),
            ));
        }
        let object = ObjectId::parse(&output.object)?;
        let page = self.tape.root()?.read_object_page(&object, offset, limit)?;
        Ok(Some((page, output.bytes, output.complete)))
    }

    /// Records the intent of a command or another effect of the current turn.
    pub fn begin(
        &self,
        kind: ExternalActionKind,
        execution: CommandExecution,
        tool_call_id: Option<String>,
    ) -> Result<ExternalActionAttempt, ExternalActionError> {
        let mut action = self.action(kind);
        action.execution = execution.into();
        action.tool_call_id = tool_call_id;
        self.record_started(action)
    }

    /// Records the start of a turn; attempts the turn starts are recorded
    /// under it. `question` is the saved question the turn continues from.
    pub fn begin_turn(
        &mut self,
        question: Option<QuestionId>,
    ) -> Result<ExternalActionAttempt, ExternalActionError> {
        let attempt = self.record_turn(question, |_| Ok(()))?;
        self.parent = Some(attempt.action.id.clone());
        Ok(attempt)
    }

    /// Records the turn that continues from the saved `question`. `_owner`
    /// proves that no other client can be continuing this conversation. The
    /// question must still hold the turn: unanswered, or answered without a
    /// model reply since. An earlier continuation whose operations may have
    /// run is reported by [`ExternalActionAttempt::interrupted`].
    pub fn begin_continuation(
        &mut self,
        question: QuestionId,
        _owner: &ConversationLock,
    ) -> Result<ExternalActionAttempt, ExternalActionError> {
        let mut interrupted = None;
        let mut attempt = self.record_turn(Some(question), |records| {
            let projection = agentor_core::project(records)
                .map_err(|error| TapeError::Projection(error.to_string()))?;
            projection
                .saved_question()
                .filter(|saved| saved.asked.question.id == question)
                .ok_or_else(|| TapeError::StaleState("question".into()))?;
            interrupted = fold(records)
                .into_iter()
                .map(|entry| entry.action)
                .rfind(|action| {
                    action.kind == ExternalActionKind::ContinueTurn
                        && action.question_id == Some(question)
                        && matches!(
                            action.status,
                            ExternalActionStatus::OutcomeUnknown
                                | ExternalActionStatus::EffectsUnconfirmed
                        )
                })
                .map(|action| action.number());
            Ok(())
        })?;
        attempt.interrupted = interrupted;
        self.parent = Some(attempt.action.id.clone());
        Ok(attempt)
    }

    /// Ends a turn an earlier session left open: nobody will continue it. The
    /// caller owns the conversation.
    pub fn end_interrupted_turn(&self, turn: &AttemptId) -> Result<(), TapeError> {
        self.tape
            .append(
                RecordKind::TurnEnded,
                Some(turn),
                None,
                &Payload::Turn(TurnPayload::Ended(TurnEnded {
                    outcome: TurnOutcome::Cancelled,
                })),
            )
            .map(|_| ())
    }

    /// Records the admission of a queued command; the turn it becomes is
    /// recorded under it ([`Self::queued_under`]).
    pub fn begin_queued_turn(
        &self,
        command: CommandId,
    ) -> Result<ExternalActionAttempt, ExternalActionError> {
        let mut action = self.action(ExternalActionKind::QueuedTurn);
        action.execution = ExternalActionExecution::Background;
        action.command_id = Some(command.0);
        self.record_started(action)
    }

    /// Records a workflow run; its steps are recorded under it.
    pub fn begin_workflow(&mut self) -> Result<ExternalActionAttempt, ExternalActionError> {
        let attempt = self.record_started(self.action(ExternalActionKind::WorkflowRun))?;
        self.parent = Some(attempt.action.id.clone());
        Ok(attempt)
    }

    pub fn begin_workflow_step(
        &self,
        step: &str,
        profile: &str,
    ) -> Result<ExternalActionAttempt, ExternalActionError> {
        let mut action = self.action(ExternalActionKind::WorkflowStep);
        action.execution = ExternalActionExecution::Background;
        action.workflow_step = Some(step.to_owned());
        action.executor = Some(profile.to_owned());
        self.record_started(action)
    }

    /// Records the intent of the MCP call of the workflow step `step` before
    /// it is dispatched. The call is never repeated once its intent is
    /// recorded, whatever its outcome ([`Self::step_call_attempted`]).
    pub fn begin_step_call(
        &self,
        step: &str,
    ) -> Result<ExternalActionAttempt, ExternalActionError> {
        let mut action = self.action(ExternalActionKind::WorkflowMcpCall);
        action.execution = ExternalActionExecution::Background;
        action.workflow_step = Some(step.to_owned());
        self.record_started(action)
    }

    /// Whether the MCP call of the workflow step `step` was ever dispatched
    /// from this conversation, in this run or an earlier one.
    pub fn step_call_attempted(&self, step: &str) -> Result<bool, ExternalActionError> {
        Ok(self.actions()?.iter().any(|action| {
            action.kind == ExternalActionKind::WorkflowMcpCall
                && action.workflow_step.as_deref() == Some(step)
        }))
    }

    /// Records the intent of a new worker turn before it starts. `conversation`
    /// is the worker's own conversation in the environment, when it is open.
    pub fn begin_agent(
        &self,
        agent: &str,
        call: Option<&str>,
        conversation: Option<&str>,
    ) -> Result<ExternalActionAttempt, ExternalActionError> {
        let mut action = self.action(ExternalActionKind::AgentTurn);
        action.execution = ExternalActionExecution::Background;
        action.executor = Some(agent.to_owned());
        action.tool_call_id = call.map(str::to_owned);
        action.conversation = conversation.map(str::to_owned);
        self.record_started(action)
    }

    /// Reattaches an observer to the latest owner attempt; this does not write
    /// a new intent or authorize starting a worker command. The caller must
    /// establish that the worker's own checkpoint belongs to this attempt.
    pub fn observe_interrupted_worker(
        &self,
        action: &ExternalAction,
    ) -> Result<Option<ExternalActionAttempt>, ExternalActionError> {
        let Some(agent) = action.executor.as_deref() else {
            return Ok(None);
        };
        let current = self.latest_agent(agent)?;
        Ok(current
            .filter(|latest| {
                latest == action
                    && latest.status == ExternalActionStatus::OutcomeUnknown
                    && latest.conversation.is_some()
            })
            .map(|latest| self.attempt(latest)))
    }

    /// Records the turn that answers `question` of `parent`: it settles the
    /// parent's question only when it completes or opens a new one.
    pub fn begin_agent_continuation(
        &self,
        parent: &ExternalAction,
        question: QuestionId,
    ) -> Result<ExternalActionAttempt, ExternalActionError> {
        let mut action = self.action(ExternalActionKind::AgentTurn);
        action.execution = ExternalActionExecution::Background;
        action.executor = parent.executor.clone();
        action.goal = parent.goal;
        action.parent_id = Some(parent.id.clone());
        action.question_id = Some(question);
        action.conversation = parent.conversation.clone();
        self.record_started(action)
    }

    /// Settles `parent`'s question without answering it: an explicit operator
    /// decision returns the assignment and abandons the question.
    pub fn reconcile_worker_question(
        &self,
        parent: &ExternalAction,
    ) -> Result<(), ExternalActionError> {
        let mut action = self.action(ExternalActionKind::WorkerReconciled);
        action.executor = parent.executor.clone();
        action.goal = parent.goal;
        action.parent_id = Some(parent.id.clone());
        action.question_id = parent.opened_question_id;
        self.record_started(action)?
            .finish(ExternalActionStatus::Completed)
    }

    pub fn begin_work_item_publication(
        mut self,
        publication: WorkItemPublication,
        executor: &str,
        goal: Option<(GoalId, GoalRevision)>,
    ) -> Result<ExternalActionAttempt, ExternalActionError> {
        self.goal = goal;
        let mut action = self.action(ExternalActionKind::WorkItemPublication);
        action.executor = Some(executor.to_owned());
        action.publication = Some(publication);
        self.record_started(action)
    }

    /// A new attempt of this scope, not yet recorded.
    fn action(&self, kind: ExternalActionKind) -> ExternalAction {
        ExternalAction {
            id: new_attempt(),
            seq: RecordSeq(0),
            kind,
            execution: ExternalActionExecution::Foreground,
            executor: self.executor.clone(),
            command_id: self.command,
            tool_call_id: None,
            question_id: None,
            opened_question_id: None,
            parent_id: self.parent.clone(),
            workflow_step: None,
            publication: None,
            goal: self.goal,
            status: ExternalActionStatus::OutcomeUnknown,
            agent_reply: None,
            reply_bytes: None,
            conversation: None,
            timeout_reason: None,
        }
    }

    fn record_turn(
        &self,
        question: Option<QuestionId>,
        check: impl FnMut(&[Record]) -> Result<(), TapeError>,
    ) -> Result<ExternalActionAttempt, ExternalActionError> {
        let mut action = self.action(if question.is_some() {
            ExternalActionKind::ContinueTurn
        } else {
            ExternalActionKind::Turn
        });
        action.question_id = question;
        let payload = Payload::Turn(TurnPayload::Started(TurnStarted {
            attempt: action.id.clone(),
            parent_attempt: action.parent_id.clone(),
            continues: question,
            executor: action.executor.clone(),
            command: action.command_id,
            goal: wire_goal(action.goal),
        }));
        let entry = TapeEntry::record(
            RecordKind::TurnStarted,
            Some(&action.id),
            action.parent_id.as_ref(),
            &payload,
        )
        .map_err(ExternalActionError::Intent)?;
        let seq = self
            .tape
            .commit_checked(&[entry], check)
            .map_err(|error| match error {
                TapeError::StaleState(_) => ExternalActionError::QuestionChanged,
                error => ExternalActionError::Intent(error),
            })?;
        action.seq = RecordSeq(seq.0);
        Ok(self.attempt(action))
    }

    fn record_started(
        &self,
        mut action: ExternalAction,
    ) -> Result<ExternalActionAttempt, ExternalActionError> {
        let seq = self
            .tape
            .append(
                RecordKind::EffectStarted,
                Some(&action.id),
                action.parent_id.as_ref(),
                &Payload::Effect(EffectPayload::Started(EffectStarted {
                    attempt: action.id.clone(),
                    kind: action.kind,
                    execution: action.execution,
                    executor: action.executor.clone(),
                    command: action.command_id,
                    tool_call: action.tool_call_id.clone(),
                    question: action.question_id,
                    workflow_step: action.workflow_step.clone(),
                    publication: action.publication.clone(),
                    goal: wire_goal(action.goal),
                    conversation: action.conversation.clone(),
                })),
            )
            .map_err(ExternalActionError::Intent)?;
        action.seq = RecordSeq(seq.0);
        if action.kind == ExternalActionKind::AgentTurn {
            self.tape
                .append(
                    RecordKind::AgentStarted,
                    Some(&action.id),
                    action.parent_id.as_ref(),
                    &Payload::Agents(AgentsPayload::Started(AgentStarted {
                        agent_id: action.executor.clone().unwrap_or_default(),
                        conversation: action.conversation.clone(),
                    })),
                )
                .map_err(ExternalActionError::Intent)?;
        }
        Ok(self.attempt(action))
    }

    fn attempt(&self, action: ExternalAction) -> ExternalActionAttempt {
        ExternalActionAttempt {
            scope: self.clone(),
            action,
            interrupted: None,
        }
    }

    /// Writes the outcome of `action` after `entries`, in one transaction.
    fn record_finished(
        &self,
        action: &ExternalAction,
        entries: &[TapeEntry],
    ) -> Result<(), TapeError> {
        let mut entries = entries.to_vec();
        let mut outcome = |kind, payload| -> Result<(), TapeError> {
            entries.push(TapeEntry::record(kind, Some(&action.id), None, &payload)?);
            Ok(())
        };
        if action.is_turn() {
            let ended = match action.status {
                ExternalActionStatus::Completed | ExternalActionStatus::Exited { .. } => {
                    Some(TurnOutcome::Completed)
                }
                ExternalActionStatus::Cancelled => Some(TurnOutcome::Cancelled),
                ExternalActionStatus::NeedsInput => Some(TurnOutcome::WaitingForInput),
                ExternalActionStatus::EffectsUnconfirmed => Some(TurnOutcome::EffectsUnconfirmed),
                ExternalActionStatus::Failed | ExternalActionStatus::TimedOut => {
                    Some(TurnOutcome::Failed)
                }
                // The turn stays open: its outcome is unknown.
                ExternalActionStatus::OutcomeUnknown => None,
            };
            if let Some(ended) = ended {
                outcome(
                    RecordKind::TurnEnded,
                    Payload::Turn(TurnPayload::Ended(TurnEnded { outcome: ended })),
                )?;
            }
        } else {
            outcome(
                RecordKind::EffectFinished,
                Payload::Effect(EffectPayload::Finished(EffectFinished {
                    attempt: action.id.clone(),
                    status: action.status,
                    reply: action.agent_reply.clone(),
                    opened_question: action.opened_question_id,
                    timeout_reason: action.timeout_reason.clone(),
                })),
            )?;
            if action.kind == ExternalActionKind::AgentTurn {
                outcome(
                    RecordKind::AgentFinished,
                    Payload::Agents(AgentsPayload::Finished(AgentFinished {
                        agent_id: action.executor.clone().unwrap_or_default(),
                    })),
                )?;
            }
        }
        if !entries.is_empty() {
            self.tape.commit(&entries)?;
        }
        Ok(())
    }

    /// The outcome of an unfinished worker turn from the worker's tape: an
    /// open turn is interrupted (input, unconfirmed effects, unknown), a
    /// closed one keeps its recorded outcome. A continuation that still sees
    /// the question it answers has not started: its outcome is unknown.
    fn derive(&self, action: &mut ExternalAction) -> ExternalActionStatus {
        let Some(conversation) = action.conversation.clone() else {
            return ExternalActionStatus::OutcomeUnknown;
        };
        let Ok(Some(tape)) = self.tape.tape_for(&conversation) else {
            return ExternalActionStatus::OutcomeUnknown;
        };
        let Ok(restored) = tape.restore() else {
            return ExternalActionStatus::OutcomeUnknown;
        };
        let needs_input = |action: &mut ExternalAction, question: &Option<QuestionId>| {
            action.opened_question_id = *question;
            ExternalActionStatus::NeedsInput
        };
        let open = restored.open_question().map(|question| question.id);
        // The open question of the worker's tape is the one this continuation
        // answers until the worker's turn moves past it.
        if open.is_some() && open == action.question_id {
            return ExternalActionStatus::OutcomeUnknown;
        }
        match restored.interrupted {
            Some(InterruptedTurn::NeedsInput) => needs_input(action, &open),
            Some(InterruptedTurn::EffectsUnconfirmed) => ExternalActionStatus::EffectsUnconfirmed,
            Some(InterruptedTurn::OutcomeUnknown) => ExternalActionStatus::OutcomeUnknown,
            None => match restored.last_outcome {
                Some(TurnOutcome::Completed) => ExternalActionStatus::Completed,
                Some(TurnOutcome::Cancelled) => ExternalActionStatus::Cancelled,
                Some(TurnOutcome::Failed) => ExternalActionStatus::Failed,
                Some(TurnOutcome::EffectsUnconfirmed) => ExternalActionStatus::EffectsUnconfirmed,
                Some(TurnOutcome::WaitingForInput) => needs_input(action, &open),
                _ => ExternalActionStatus::OutcomeUnknown,
            },
        }
    }
}

/// The retained stream that holds a worker's full reply.
pub const REPLY_STREAM: &str = "reply";

/// One attempt while folding: whether its outcome is recorded.
struct Entry {
    action: ExternalAction,
    finished: bool,
}

/// Folds tape records into attempts with their recorded outcomes, in the
/// order of their first records.
fn fold(records: &[Record]) -> Vec<Entry> {
    let mut entries: Vec<Entry> = Vec::new();
    let mut index: BTreeMap<String, usize> = BTreeMap::new();
    let goal =
        |goal: Option<(u64, u64)>| goal.map(|(id, revision)| (GoalId(id), GoalRevision(revision)));
    for record in records {
        match &record.payload {
            Payload::Turn(TurnPayload::Started(started)) => {
                index.insert(started.attempt.0.clone(), entries.len());
                entries.push(Entry {
                    action: ExternalAction {
                        id: started.attempt.clone(),
                        seq: record.session.seq,
                        kind: if started.continues.is_some() {
                            ExternalActionKind::ContinueTurn
                        } else {
                            ExternalActionKind::Turn
                        },
                        execution: ExternalActionExecution::Foreground,
                        executor: started.executor.clone(),
                        command_id: started.command,
                        tool_call_id: None,
                        question_id: started.continues,
                        opened_question_id: None,
                        parent_id: started.parent_attempt.clone(),
                        workflow_step: None,
                        publication: None,
                        goal: goal(started.goal),
                        status: ExternalActionStatus::OutcomeUnknown,
                        agent_reply: None,
                        reply_bytes: None,
                        conversation: None,
                        timeout_reason: None,
                    },
                    finished: false,
                });
            }
            Payload::Turn(TurnPayload::Ended(ended)) => {
                let Some(entry) = record
                    .attempt
                    .as_ref()
                    .and_then(|attempt| index.get(attempt.as_str()))
                    .map(|&at| &mut entries[at])
                else {
                    continue;
                };
                entry.finished = true;
                entry.action.status = match ended.outcome {
                    TurnOutcome::Completed => ExternalActionStatus::Completed,
                    TurnOutcome::Cancelled => ExternalActionStatus::Cancelled,
                    TurnOutcome::WaitingForInput => ExternalActionStatus::NeedsInput,
                    TurnOutcome::EffectsUnconfirmed => ExternalActionStatus::EffectsUnconfirmed,
                    _ => ExternalActionStatus::Failed,
                };
            }
            Payload::Effect(EffectPayload::Started(started)) => {
                index.insert(started.attempt.0.clone(), entries.len());
                entries.push(Entry {
                    action: ExternalAction {
                        id: started.attempt.clone(),
                        seq: record.session.seq,
                        kind: started.kind,
                        execution: started.execution,
                        executor: started.executor.clone(),
                        command_id: started.command,
                        tool_call_id: started.tool_call.clone(),
                        question_id: started.question,
                        opened_question_id: None,
                        parent_id: record.parent_attempt.clone(),
                        workflow_step: started.workflow_step.clone(),
                        publication: started.publication.clone(),
                        goal: goal(started.goal),
                        status: ExternalActionStatus::OutcomeUnknown,
                        agent_reply: None,
                        reply_bytes: None,
                        conversation: started.conversation.clone(),
                        timeout_reason: None,
                    },
                    finished: false,
                });
            }
            Payload::Effect(EffectPayload::Finished(finished)) => {
                let Some(&at) = index.get(finished.attempt.as_str()) else {
                    continue;
                };
                let entry = &mut entries[at];
                entry.finished = true;
                entry.action.status = finished.status;
                entry.action.agent_reply = finished.reply.clone();
                entry.action.opened_question_id = finished.opened_question;
                entry.action.timeout_reason = finished.timeout_reason.clone();
            }
            Payload::Effect(EffectPayload::Output(output)) if output.stream == REPLY_STREAM => {
                if let Some(&at) = index.get(output.attempt.as_str()) {
                    entries[at].action.reply_bytes = Some(output.bytes);
                }
            }
            _ => {}
        }
    }
    entries
}

fn wire_goal(goal: Option<(GoalId, GoalRevision)>) -> Option<(u64, u64)> {
    goal.map(|(id, revision)| (id.0, revision.0))
}

impl ExternalActionAttempt {
    pub fn id(&self) -> &AttemptId {
        &self.action.id
    }

    /// The attempt's number within its conversation.
    pub fn number(&self) -> AttemptNumber {
        self.action.number()
    }

    /// The recorded intent.
    pub fn action(&self) -> &ExternalAction {
        &self.action
    }

    /// The earlier continuation of the same question that left no settled
    /// outcome: its operations may already have run.
    pub fn interrupted(&self) -> Option<AttemptNumber> {
        self.interrupted
    }

    /// Publishes an output stream of the attempt as an object of the
    /// environment and records the reference; the attempt's outcome does not
    /// change. `complete` means the capture reached its end without losing
    /// bytes; a stream over the retained limit keeps its prefix and is marked
    /// incomplete. Returns the retained size.
    pub fn retain_diagnostic(
        &self,
        stream: &str,
        complete: bool,
        mut reader: impl Read,
    ) -> Result<u64, TapeError> {
        let tape = self.scope.tape();
        let root = tape.root()?;
        let mut object = root
            .begin_object()
            .map_err(agentor_storage::EnvironmentError::from)?;
        let mut buffer = vec![0; 64 * 1024];
        let mut bytes = 0_u64;
        let mut complete = complete;
        let written: std::io::Result<()> = (|| {
            loop {
                let read = match reader.read(&mut buffer) {
                    Ok(0) => return Ok(()),
                    Ok(read) => read,
                    Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(error) => return Err(error),
                };
                let room = MAX_STREAM_BYTES.saturating_sub(bytes).min(read as u64) as usize;
                object.write(&buffer[..room])?;
                bytes += room as u64;
                if room < read {
                    complete = false;
                    return Ok(());
                }
            }
        })();
        if let Err(error) = written {
            let _ = object.abort();
            return Err(agentor_storage::EnvironmentError::from(error).into());
        }
        // The object exists before the record that refers to it.
        let object = object.publish(&root)?;
        tape.append(
            RecordKind::EffectOutput,
            Some(&self.action.id),
            None,
            &Payload::Effect(EffectPayload::Output(EffectOutput {
                attempt: self.action.id.clone(),
                stream: stream.to_owned(),
                object: object.as_str().to_owned(),
                bytes,
                complete,
            })),
        )?;
        Ok(bytes)
    }

    /// Outcomes are observational. A failed update leaves the attempt without
    /// an outcome; it cannot undo a completed turn or its independently saved
    /// history.
    pub fn finish_turn(self, status: ExternalActionStatus) {
        if let Err(error) = self.finish(status) {
            agentor_diagnostics::warn!(event = "turn_outcome_not_recorded", %error);
        }
    }

    /// Ends the turn together with `entries`, in one transaction: what the
    /// turn leaves for later exists exactly when the turn has ended.
    pub fn finish_turn_with(
        self,
        status: ExternalActionStatus,
        entries: &[TapeEntry],
    ) -> Result<(), ExternalActionError> {
        let mut action = self.action.clone();
        action.status = status;
        self.scope
            .record_finished(&action, entries)
            .map_err(ExternalActionError::Outcome)
    }

    pub fn finish(self, status: ExternalActionStatus) -> Result<(), ExternalActionError> {
        self.finish_worker(status, None, None)
    }

    /// Records the outcome with the preview of the worker's reply and the
    /// question it opened, when the attempt is a worker turn.
    pub fn finish_worker(
        self,
        status: ExternalActionStatus,
        reply: Option<String>,
        opened_question_id: Option<QuestionId>,
    ) -> Result<(), ExternalActionError> {
        let mut action = self.action.clone();
        action.status = status;
        action.agent_reply = reply;
        action.opened_question_id = opened_question_id;
        self.scope
            .record_finished(&action, &[])
            .map_err(ExternalActionError::Outcome)
    }

    /// Records the outcome of a command, retrying a failed write: the command
    /// has already run and must never be repeated because its outcome could
    /// not be saved. `reason` explains a timeout.
    pub async fn persist_command(
        &self,
        status: ExternalActionStatus,
        reason: Option<&str>,
    ) -> Result<(), ExternalActionError> {
        let mut action = self.action.clone();
        action.status = status;
        action.timeout_reason = reason
            .filter(|_| matches!(status, ExternalActionStatus::TimedOut))
            .map(str::to_owned);
        for delay in [50, 200, 750] {
            if self.scope.record_finished(&action, &[]).is_ok() {
                return Ok(());
            }
            tokio::time::sleep(std::time::Duration::from_millis(delay)).await;
        }
        self.scope
            .record_finished(&action, &[])
            .map_err(ExternalActionError::Outcome)
    }
}

// Only a durably successful answer can settle a question. Cancelled/failed
// answers leave the parent open. A successful answer may itself open a new
// question, which is tracked independently by its attempt.
fn unresolved(actions: Vec<ExternalAction>) -> Vec<ExternalAction> {
    use ExternalActionKind::AgentTurn;
    use ExternalActionStatus::{Completed, EffectsUnconfirmed, NeedsInput, OutcomeUnknown};
    let position: BTreeMap<&str, usize> = actions
        .iter()
        .enumerate()
        .map(|(at, action)| (action.id.as_str(), at))
        .collect();
    let settled: BTreeSet<usize> = actions
        .iter()
        .enumerate()
        .filter_map(|(at, child)| {
            let parent_at = *position.get(child.parent_id.as_ref()?.as_str())?;
            let parent = &actions[parent_at];
            let resolution = (child.kind == AgentTurn
                && matches!(child.status, Completed | NeedsInput)
                && child.question_id.is_some())
                || (child.kind == ExternalActionKind::WorkerReconciled
                    && child.status == Completed);
            (parent_at < at
                && resolution
                && parent.kind == AgentTurn
                && parent.status == NeedsInput
                && child.executor.is_some()
                && child.executor == parent.executor
                && child.goal == parent.goal
                && child.question_id == parent.opened_question_id)
                .then_some(parent_at)
        })
        .collect();
    actions
        .into_iter()
        .enumerate()
        .filter(|(at, action)| {
            matches!(action.status, OutcomeUnknown | EffectsUnconfirmed)
                || action.status == NeedsInput && !settled.contains(at)
        })
        .map(|(_, action)| action)
        .collect()
}

/// A fresh attempt identity: random, safe in file names and lock names and
/// within the storage's 64-character limit.
fn new_attempt() -> AttemptId {
    let mut bytes = [0u8; 16];
    let _ = getrandom::fill(&mut bytes);
    let hash = blake3::hash(&bytes).to_hex();
    AttemptId(format!("attempt-{}", &hash[..32]))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tape::fixture::environment;
    use agentor_protocol::{
        DialoguePayload, Question, QuestionAsked, QuestionId, QuestionOption, TurnPayload,
        TurnStarted,
    };

    fn question(id: u64) -> Question {
        Question {
            id: QuestionId(id),
            text: "Continue?".into(),
            options: Vec::<QuestionOption>::new(),
            multiple: false,
        }
    }

    #[test]
    fn attempts_fold_back_with_recorded_and_derived_outcomes() {
        let (_directory, store, owner) = environment();
        let tape = SessionTape::new(store, owner);
        let scope = ExternalActions::new(tape.clone());
        let first = scope
            .begin_agent("one", Some("call-1"), Some("worker"))
            .expect("intent");
        assert!(scope.knows_worker("one").expect("known"));
        // Unfinished and latest: the worker's tape decides.
        let actions = scope.actions().expect("actions");
        assert_eq!(actions.len(), 1);
        assert_eq!(actions[0].status, ExternalActionStatus::OutcomeUnknown);
        assert_eq!(actions[0].conversation.as_deref(), Some("worker"));
        assert_eq!(actions[0].tool_call_id.as_deref(), Some("call-1"));

        let worker = tape.tape_for("worker").expect("worker").expect("tape");
        worker
            .append(
                RecordKind::TurnStarted,
                None,
                None,
                &Payload::Turn(TurnPayload::Started(TurnStarted::new(
                    AttemptId::new("turn-1").expect("attempt"),
                ))),
            )
            .expect("turn");
        worker
            .append(
                RecordKind::QuestionAsked,
                None,
                None,
                &Payload::Dialogue(DialoguePayload::QuestionAsked(QuestionAsked {
                    assignment_attached: None,
                    skill: None,
                    call_id: "question-3".into(),
                    question: question(3),
                })),
            )
            .expect("question");
        let actions = scope.actions().expect("actions");
        assert_eq!(actions[0].status, ExternalActionStatus::NeedsInput);
        assert_eq!(actions[0].opened_question_id, Some(QuestionId(3)));

        first
            .finish_worker(
                ExternalActionStatus::NeedsInput,
                Some("saved a question".into()),
                Some(QuestionId(3)),
            )
            .expect("outcome");
        let actions = scope.actions().expect("actions");
        assert_eq!(actions[0].agent_reply.as_deref(), Some("saved a question"));
        assert_eq!(
            scope.latest_agent("one").expect("latest"),
            Some(actions[0].clone())
        );

        // A continuation settles the question only when it completes.
        let continuation = scope
            .begin_agent_continuation(&actions[0], QuestionId(3))
            .expect("continuation");
        let unresolved = scope.unresolved_workers("one", None).expect("unresolved");
        assert_eq!(unresolved.len(), 2);
        assert!(matches!(
            scope.unanswered_worker("one", QuestionId(3)),
            Err(ExternalActionError::ContinuationBlocked(_))
        ));
        continuation
            .finish(ExternalActionStatus::Completed)
            .expect("outcome");
        assert!(
            scope
                .unresolved_workers("one", None)
                .expect("none")
                .is_empty()
        );
        assert!(matches!(
            scope.unanswered_worker("one", QuestionId(3)),
            Err(ExternalActionError::WorkerQuestionMismatch)
        ));
    }

    #[test]
    fn publications_and_goal_references_fold_back() {
        let (_directory, store, owner) = environment();
        let tape = SessionTape::new(store.clone(), owner.clone());
        let mut scope = ExternalActions::new(tape.clone());
        scope.set_goal(GoalId(4), GoalRevision(1));
        let publication = WorkItemPublication {
            work_item: "item".into(),
            change_set: "work-item-abc".into(),
        };
        scope
            .clone()
            .begin_work_item_publication(publication.clone(), "one", scope.goal_reference())
            .expect("intent")
            .finish(ExternalActionStatus::Cancelled)
            .expect("outcome");
        let actions = scope.actions().expect("actions");
        assert_eq!(actions.len(), 1);
        assert_eq!(actions[0].kind, ExternalActionKind::WorkItemPublication);
        assert_eq!(actions[0].publication, Some(publication));
        assert_eq!(actions[0].goal, Some((GoalId(4), GoalRevision(1))));
        assert_eq!(actions[0].status, ExternalActionStatus::Cancelled);
        assert_eq!(scope.unresolved_for_goal(GoalId(4)).expect("none").len(), 0);
        assert_eq!(scope.worker_conversation("one").expect("none"), None);
        assert!(!scope.knows_worker("one").expect("unknown"));
        // One record carries the intent and one the outcome.
        let records = tape.records(Seq(0)).expect("records");
        let kinds: Vec<_> = records.iter().map(|record| record.kind).collect();
        assert_eq!(
            kinds,
            [RecordKind::EffectStarted, RecordKind::EffectFinished]
        );
    }

    #[test]
    fn turns_and_their_commands_fold_back_with_numbers_and_output() {
        let (_directory, store, owner) = environment();
        let tape = SessionTape::new(store, owner);
        let mut scope = ExternalActions::new(tape.clone());
        let turn = scope.begin_turn(None).expect("turn");
        let command = scope
            .begin(
                ExternalActionKind::Shell,
                CommandExecution::Background,
                Some("call-7".into()),
            )
            .expect("command");
        assert_eq!(
            scope.turn_reference(),
            Some(format!("owner/{}", turn.id().as_str()))
        );
        assert_eq!(
            command
                .retain_diagnostic("stdout", true, &b"first line\nsecond"[..])
                .expect("retained"),
            17
        );
        let exited = ExternalActionStatus::Exited {
            exit_code: Some(0),
            success: true,
        };
        command.clone().finish(exited).expect("outcome");
        turn.finish_turn(ExternalActionStatus::NeedsInput);

        let actions = scope.actions().expect("actions");
        assert_eq!(actions.len(), 2);
        assert_eq!(actions[0].kind, ExternalActionKind::Turn);
        assert_eq!(actions[0].status, ExternalActionStatus::NeedsInput);
        assert_eq!(actions[1].kind, ExternalActionKind::Shell);
        assert_eq!(actions[1].execution, ExternalActionExecution::Background);
        assert_eq!(actions[1].parent_id.as_ref(), Some(&actions[0].id));
        assert_eq!(actions[1].tool_call_id.as_deref(), Some("call-7"));
        assert_eq!(actions[1].status, exited);
        assert_eq!(actions[1].number(), command.number());
        // A turn waiting for the user's answer is not an uncertainty.
        assert_eq!(
            scope.recovery(Seq(i64::MAX as u64)).expect("recovery"),
            Recovery {
                unsettled: vec![],
                latest_turn_cancelled: false
            }
        );

        assert_eq!(
            scope
                .diagnostic_page(command.number(), "stdout", 6, 4)
                .expect("page"),
            Some((b"line".to_vec(), 17, true))
        );
        assert_eq!(
            scope
                .diagnostic_page(command.number(), "stderr", 0, 4)
                .expect("page"),
            None
        );
        assert!(
            scope
                .diagnostic_page(command.number(), "stdout", 18, 4)
                .is_err()
        );
    }

    #[test]
    fn a_question_is_continued_once_and_an_interrupted_continuation_is_reported() {
        let (_directory, store, owner) = environment();
        let tape = SessionTape::new(store, owner);
        let mut scope = ExternalActions::new(tape.clone());
        let turn = scope.begin_turn(None).expect("turn");
        tape.append(
            RecordKind::QuestionAsked,
            Some(turn.id()),
            None,
            &Payload::Dialogue(DialoguePayload::QuestionAsked(QuestionAsked {
                assignment_attached: None,
                skill: None,
                call_id: "ask".into(),
                question: question(5),
            })),
        )
        .expect("question");
        turn.finish_turn(ExternalActionStatus::NeedsInput);

        let owner = tape.acquire().expect("owner");
        // Another question cannot be continued.
        assert!(matches!(
            scope.clone().begin_continuation(QuestionId(6), &owner),
            Err(ExternalActionError::QuestionChanged)
        ));
        let first = scope
            .clone()
            .begin_continuation(QuestionId(5), &owner)
            .expect("continuation");
        assert_eq!(first.interrupted(), None);
        // While it runs, the conversation has one owner.
        assert!(tape.acquire().is_err());
        let number = first.number();
        // The first continuation ends without an outcome: the next one knows.
        drop(first);
        let second = scope
            .clone()
            .begin_continuation(QuestionId(5), &owner)
            .expect("continuation");
        assert_eq!(second.interrupted(), Some(number));
        second.finish_turn(ExternalActionStatus::Cancelled);
        assert!(
            scope
                .recovery(Seq(i64::MAX as u64))
                .expect("recovery")
                .latest_turn_cancelled
        );
    }
}
