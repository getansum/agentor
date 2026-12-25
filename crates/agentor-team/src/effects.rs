//! External effects of the owner conversation: delegated worker turns, work
//! item publications and reconciliation of a worker's question.
//!
//! The intent is recorded in the owner's tape before the launch; the outcome
//! is a separate record. A missing outcome means "outcome unknown", not "the
//! action never ran": for a worker's latest turn it is derived from the
//! worker's own tape ([`agentor_core::InterruptedTurn`]).
//!
//! Every attempt writes one structured detail in the Team group
//! (`team_changed`, [`Detail`]) — the single source of the team's fields — and
//! projects it for clients as `effect_started`/`effect_finished` and, for
//! workers, `agent_started`/`agent_finished`. The detail goes first: it is
//! atomic, the projections are derived from it.

use std::collections::{BTreeMap, BTreeSet};

use agentor_core::{GoalId, GoalRevision, GoalSnapshot, InterruptedTurn};
use agentor_protocol::{
    AttemptId, EffectFinished, EffectPayload, EffectStarted, Payload, QuestionId, RecordKind,
    RecordSeq, TeamChanged, TeamPayload, TurnOutcome,
};
use agentor_storage::Seq;
use agentor_workspace::WorkspaceRoot;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::tape::{SessionTape, TapeError};

pub use agentor_protocol::{ExternalActionKind, ExternalActionStatus, WorkItemPublication};

/// The Agents payload group is not re-exported by `agentor-protocol`; its
/// wire shape is fixed by `Payload`'s tags (`group`/`payload` and `kind`),
/// so the records are written and read as values.
fn agents_record(kind: RecordKind, agent: &str, conversation: Option<&str>) -> Value {
    match kind {
        RecordKind::AgentStarted => {
            let mut payload = serde_json::Map::new();
            payload.insert("kind".into(), Value::from("started"));
            payload.insert("agent_id".into(), Value::from(agent));
            if let Some(conversation) = conversation {
                payload.insert("conversation".into(), Value::from(conversation));
            }
            json!({"group": "agents", "payload": payload})
        }
        RecordKind::AgentFinished => json!({
            "group": "agents",
            "payload": {"kind": "finished", "agent_id": agent}
        }),
        _ => unreachable!("only agent records are written as values"),
    }
}

#[derive(Debug, thiserror::Error)]
pub enum ExternalActionError {
    #[error(
        "continuation blocked by tape attempt {0}; inspect session actions before starting a new dialogue"
    )]
    ContinuationBlocked(AttemptId),
    #[error(
        "cannot reconcile saved worker question with the owner tape; inspect the worker checkpoint and session actions"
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

/// One attempt in the owner's tape, without program arguments, scripts or
/// output. Folded from the records [`ExternalActions`] writes.
#[derive(Debug, Clone, Eq, PartialEq, Serialize)]
pub struct ExternalAction {
    pub id: AttemptId,
    /// Position of the attempt's first record: the order of attempts.
    pub seq: RecordSeq,
    pub kind: ExternalActionKind,
    /// The worker instance a turn or reconciliation belongs to.
    pub executor: Option<String>,
    pub tool_call_id: Option<String>,
    /// Saved question being continued, when the attempt answers one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub question_id: Option<QuestionId>,
    /// Question opened by this attempt, distinct from the question it answered.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub opened_question_id: Option<QuestionId>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent_id: Option<AttemptId>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub publication: Option<WorkItemPublication>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub goal: Option<(GoalId, GoalRevision)>,
    pub status: ExternalActionStatus,
    /// Preview of the worker's reply, for the coordinator's status view.
    #[serde(skip)]
    pub agent_reply: Option<String>,
    /// The worker's conversation in the environment, from `agent_started`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub conversation: Option<String>,
    /// Position of the first record in the environment tape: the stable
    /// identity of the attempt across restarts (`seq`, not the numeric ID of
    /// the retired journal).
    #[serde(skip)]
    pub record_seq: u64,
}

impl ExternalAction {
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
}

/// The team's detail of one attempt, recorded as `team_changed.change`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
enum Detail {
    AgentTurnStarted {
        attempt: AttemptId,
        agent: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tool_call: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        question: Option<QuestionId>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        parent_attempt: Option<AttemptId>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        goal: Option<(GoalId, GoalRevision)>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        conversation: Option<String>,
    },
    AgentTurnFinished {
        attempt: AttemptId,
        status: ExternalActionStatus,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reply: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        opened_question: Option<QuestionId>,
    },
    PublicationStarted {
        attempt: AttemptId,
        publication: WorkItemPublication,
        executor: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        goal: Option<(GoalId, GoalRevision)>,
    },
    PublicationFinished {
        attempt: AttemptId,
        status: ExternalActionStatus,
    },
    WorkerQuestionReconciled {
        attempt: AttemptId,
        agent: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        question: Option<QuestionId>,
        parent_attempt: AttemptId,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        goal: Option<(GoalId, GoalRevision)>,
    },
}

impl Detail {
    fn started(action: &ExternalAction) -> Self {
        match action.kind {
            ExternalActionKind::AgentTurn => Self::AgentTurnStarted {
                attempt: action.id.clone(),
                agent: action.executor.clone().unwrap_or_default(),
                tool_call: action.tool_call_id.clone(),
                question: action.question_id,
                parent_attempt: action.parent_id.clone(),
                goal: action.goal,
                conversation: action.conversation.clone(),
            },
            ExternalActionKind::WorkItemPublication => Self::PublicationStarted {
                attempt: action.id.clone(),
                publication: action.publication.clone().unwrap_or(WorkItemPublication {
                    work_item: String::new(),
                    change_set: String::new(),
                }),
                executor: action.executor.clone().unwrap_or_default(),
                goal: action.goal,
            },
            ExternalActionKind::WorkerReconciled => Self::WorkerQuestionReconciled {
                attempt: action.id.clone(),
                agent: action.executor.clone().unwrap_or_default(),
                question: action.question_id,
                parent_attempt: action
                    .parent_id
                    .clone()
                    .unwrap_or_else(|| action.id.clone()),
                goal: action.goal,
            },
            _ => unreachable!("the team records only its own effect kinds"),
        }
    }

    fn finished(action: &ExternalAction) -> Self {
        match action.kind {
            ExternalActionKind::AgentTurn => Self::AgentTurnFinished {
                attempt: action.id.clone(),
                status: action.status,
                reply: action.agent_reply.clone(),
                opened_question: action.opened_question_id,
            },
            ExternalActionKind::WorkItemPublication => Self::PublicationFinished {
                attempt: action.id.clone(),
                status: action.status,
            },
            ExternalActionKind::WorkerReconciled => Self::WorkerQuestionReconciled {
                attempt: action.id.clone(),
                agent: action.executor.clone().unwrap_or_default(),
                question: action.question_id,
                parent_attempt: action
                    .parent_id
                    .clone()
                    .unwrap_or_else(|| action.id.clone()),
                goal: action.goal,
            },
            _ => unreachable!("the team records only its own effect kinds"),
        }
    }
}

/// The operation scope of one owner conversation: records the team's external
/// effects in its tape and folds them back. A closed goal remains visible in
/// the dialogue, but a new turn (including a queued follow-up) must not
/// dispatch work under it, so the goal reference is set per operation.
#[derive(Clone)]
pub struct ExternalActions {
    tape: SessionTape,
    goal: Option<(GoalId, GoalRevision)>,
}

/// The receipt of one recorded intent. Dropping it leaves the attempt without
/// an outcome ("outcome unknown"); finishing writes the outcome.
#[derive(Clone)]
pub struct ExternalActionAttempt {
    scope: ExternalActions,
    action: ExternalAction,
}

impl ExternalActions {
    pub fn new(tape: SessionTape) -> Self {
        Self { tape, goal: None }
    }

    /// The owner conversation's tape.
    pub fn tape(&self) -> &SessionTape {
        &self.tape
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

    /// The owner's saved goal, read from its tape.
    pub fn owner_goal(&self) -> Result<Option<GoalSnapshot>, TapeError> {
        self.tape.goal()
    }

    /// Whether the owner conversation is bound to `root` as its working root:
    /// only such a conversation owns project data (coding records, Undo
    /// history) of this checkout.
    pub fn project_owner(&self, root: &WorkspaceRoot) -> Result<bool, TapeError> {
        Ok(self
            .tape
            .project_root()?
            .is_some_and(|bound| bound == *root))
    }

    /// All attempts of the owner conversation, in tape order. An unfinished
    /// worker turn takes its outcome from the worker's tape when it is that
    /// worker's latest turn; otherwise the outcome stays unknown.
    pub fn actions(&self) -> Result<Vec<ExternalAction>, ExternalActionError> {
        let entries = self.fold().map_err(ExternalActionError::Read)?;
        let mut latest = BTreeMap::new();
        for (at, entry) in entries.iter().enumerate() {
            if entry.kind == Some(ExternalActionKind::AgentTurn) {
                latest.insert(entry.action.executor.clone(), at);
            }
        }
        let mut actions = Vec::with_capacity(entries.len());
        for (at, mut entry) in entries.into_iter().enumerate() {
            entry.action.kind = entry.kind.unwrap_or(ExternalActionKind::Turn);
            entry.action.status = match entry.outcome {
                Some(status) => status,
                None if entry.action.kind == ExternalActionKind::AgentTurn
                    && latest.get(&entry.action.executor) == Some(&at) =>
                {
                    self.derive(&mut entry.action)
                }
                None => ExternalActionStatus::OutcomeUnknown,
            };
            actions.push(entry.action);
        }
        Ok(actions)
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
            return Err(ExternalActionError::ContinuationBlocked(action.id.clone()));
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
            .actions()?
            .into_iter()
            .rev()
            .find(|action| {
                action.kind == ExternalActionKind::AgentTurn
                    && action.executor.as_deref() == Some(agent)
            })
            .and_then(|action| action.conversation))
    }

    /// Whether `agent` was ever started from this conversation: reopening
    /// its session rejoins the team instead of adding a duplicate member.
    pub fn knows_worker(&self, agent: &str) -> Result<bool, ExternalActionError> {
        Ok(self.actions()?.iter().any(|action| {
            action.kind == ExternalActionKind::AgentTurn
                && action.executor.as_deref() == Some(agent)
        }))
    }

    /// The worker's unanswered question, read from the worker's own tape as
    /// the owner recorded it in `agent_started`. `None` when the worker was
    /// never recorded, its conversation is gone, or it has no open question.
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
            .map(|restored| restored.open_question)
            .map_err(ExternalActionError::Read)
    }

    /// Records the intent of a new worker turn before it starts. `conversation`
    /// is the worker's own conversation in the environment, when it is open.
    pub fn begin_agent(
        &self,
        agent: &str,
        call: Option<&str>,
        conversation: Option<&str>,
    ) -> Result<ExternalActionAttempt, ExternalActionError> {
        let mut action = self.action(ExternalActionKind::AgentTurn, "agent");
        action.executor = Some(agent.to_owned());
        action.tool_call_id = call.map(str::to_owned);
        action.conversation = conversation.map(str::to_owned);
        self.begin(action)
    }

    /// Records the turn that answers `question` of `parent`: it settles the
    /// parent's question only when it completes or opens a new one.
    pub fn begin_agent_continuation(
        &self,
        parent: &ExternalAction,
        question: QuestionId,
    ) -> Result<ExternalActionAttempt, ExternalActionError> {
        let mut action = self.action(ExternalActionKind::AgentTurn, "agent");
        action.executor = parent.executor.clone();
        action.goal = parent.goal;
        action.parent_id = Some(parent.id.clone());
        action.question_id = Some(question);
        action.conversation = parent.conversation.clone();
        self.begin(action)
    }

    /// Settles `parent`'s question without answering it: an explicit operator
    /// decision returns the assignment and abandons the question.
    pub fn reconcile_worker_question(
        &self,
        parent: &ExternalAction,
    ) -> Result<(), ExternalActionError> {
        let mut action = self.action(ExternalActionKind::WorkerReconciled, "reconcile");
        action.executor = parent.executor.clone();
        action.goal = parent.goal;
        action.parent_id = Some(parent.id.clone());
        action.question_id = parent.opened_question_id;
        let attempt = self.begin(action)?;
        attempt.finish(ExternalActionStatus::Completed)
    }

    pub fn begin_work_item_publication(
        mut self,
        publication: WorkItemPublication,
        executor: &str,
        goal: Option<(GoalId, GoalRevision)>,
    ) -> Result<ExternalActionAttempt, ExternalActionError> {
        self.goal = goal;
        let mut action = self.action(ExternalActionKind::WorkItemPublication, "publication");
        action.executor = Some(executor.to_owned());
        action.publication = Some(publication);
        self.begin(action)
    }

    fn action(&self, kind: ExternalActionKind, prefix: &str) -> ExternalAction {
        ExternalAction {
            id: new_attempt(prefix),
            seq: RecordSeq(0),
            kind,
            executor: None,
            tool_call_id: None,
            question_id: None,
            opened_question_id: None,
            parent_id: None,
            publication: None,
            goal: self.goal,
            status: ExternalActionStatus::OutcomeUnknown,
            agent_reply: None,
            conversation: None,
            record_seq: 0,
        }
    }

    fn begin(&self, action: ExternalAction) -> Result<ExternalActionAttempt, ExternalActionError> {
        let encode = |detail: Detail| -> Result<Payload, ExternalActionError> {
            Ok(Payload::Team(TeamPayload::Changed(TeamChanged {
                change: serde_json::to_value(detail)
                    .map_err(|error| ExternalActionError::Intent(TapeError::Record(error)))?,
            })))
        };
        // The detail is the record of intent: atomic and complete.
        self.tape
            .append(
                RecordKind::TeamChanged,
                Some(&action.id),
                action.parent_id.as_ref(),
                &encode(Detail::started(&action))?,
            )
            .map_err(ExternalActionError::Intent)?;
        self.tape
            .append(
                RecordKind::EffectStarted,
                Some(&action.id),
                action.parent_id.as_ref(),
                &Payload::Effect(EffectPayload::Started(EffectStarted {
                    attempt: action.id.clone(),
                    kind: kind_name(action.kind),
                    summary: summary(&action),
                })),
            )
            .map_err(ExternalActionError::Intent)?;
        if action.kind == ExternalActionKind::AgentTurn {
            self.tape
                .append_value(
                    RecordKind::AgentStarted,
                    Some(&action.id),
                    action.parent_id.as_ref(),
                    agents_record(
                        RecordKind::AgentStarted,
                        action.executor.as_deref().unwrap_or_default(),
                        action.conversation.as_deref(),
                    ),
                )
                .map_err(ExternalActionError::Intent)?;
        }
        Ok(ExternalActionAttempt {
            scope: self.clone(),
            action,
        })
    }

    fn finish(&self, action: &ExternalAction) -> Result<(), ExternalActionError> {
        let encode = || -> Result<Payload, ExternalActionError> {
            Ok(Payload::Team(TeamPayload::Changed(TeamChanged {
                change: serde_json::to_value(Detail::finished(action))
                    .map_err(|error| ExternalActionError::Outcome(TapeError::Record(error)))?,
            })))
        };
        let record = |kind, payload| -> Result<Seq, ExternalActionError> {
            self.tape
                .append(kind, Some(&action.id), None, &payload)
                .map_err(ExternalActionError::Outcome)
        };
        record(RecordKind::TeamChanged, encode()?)?;
        record(
            RecordKind::EffectFinished,
            Payload::Effect(EffectPayload::Finished(EffectFinished {
                attempt: action.id.clone(),
                status: action.status,
            })),
        )?;
        if action.kind == ExternalActionKind::AgentTurn {
            self.tape
                .append_value(
                    RecordKind::AgentFinished,
                    Some(&action.id),
                    None,
                    agents_record(
                        RecordKind::AgentFinished,
                        action.executor.as_deref().unwrap_or_default(),
                        None,
                    ),
                )
                .map_err(ExternalActionError::Outcome)?;
        }
        Ok(())
    }

    /// Folds the owner's tape into attempts with their recorded outcomes, if
    /// any. The kind is known once a team record names it.
    fn fold(&self) -> Result<Vec<Entry>, TapeError> {
        let records = self.tape.records(Seq(0))?;
        let mut entries: Vec<Entry> = Vec::new();
        let mut index: BTreeMap<String, usize> = BTreeMap::new();
        for record in &records {
            let seq = record.session.seq;
            match &record.payload {
                Payload::Effect(EffectPayload::Started(started)) => {
                    let Ok(kind) = serde_json::from_value::<ExternalActionKind>(
                        serde_json::Value::String(started.kind.clone()),
                    ) else {
                        continue;
                    };
                    let at = entry(&mut entries, &mut index, seq, &started.attempt);
                    let entry = &mut entries[at];
                    entry.kind.get_or_insert(kind);
                    if entry.action.parent_id.is_none() {
                        entry.action.parent_id = record.parent_attempt.clone();
                    }
                }
                Payload::Effect(EffectPayload::Finished(finished)) => {
                    let at = entry(&mut entries, &mut index, seq, &finished.attempt);
                    entries[at].outcome = Some(finished.status);
                }
                Payload::Agents(_) => {
                    // The Agents group is read as its wire value; see `agents_record`.
                    let Some(attempt) = &record.attempt else {
                        continue;
                    };
                    let Ok(Value::Object(started)) =
                        serde_json::to_value(&record.payload).map(|value| value["payload"].clone())
                    else {
                        continue;
                    };
                    if started.get("kind").and_then(Value::as_str) != Some("started") {
                        continue;
                    }
                    let at = entry(&mut entries, &mut index, seq, attempt);
                    let entry = &mut entries[at];
                    entry.kind.get_or_insert(ExternalActionKind::AgentTurn);
                    if let Some(agent) = started.get("agent_id").and_then(Value::as_str) {
                        entry.action.executor = Some(agent.to_owned());
                    }
                    if entry.action.conversation.is_none()
                        && let Some(conversation) =
                            started.get("conversation").and_then(Value::as_str)
                    {
                        entry.action.conversation = Some(conversation.to_owned());
                    }
                }
                Payload::Team(TeamPayload::Changed(changed)) => {
                    let Ok(detail) = serde_json::from_value::<Detail>(changed.change.clone())
                    else {
                        continue;
                    };
                    let at = match &detail {
                        Detail::AgentTurnStarted { attempt, .. }
                        | Detail::AgentTurnFinished { attempt, .. }
                        | Detail::PublicationStarted { attempt, .. }
                        | Detail::PublicationFinished { attempt, .. }
                        | Detail::WorkerQuestionReconciled { attempt, .. } => {
                            entry(&mut entries, &mut index, seq, attempt)
                        }
                    };
                    let entry = &mut entries[at];
                    match detail {
                        Detail::AgentTurnStarted {
                            attempt: _,
                            agent,
                            tool_call,
                            question,
                            parent_attempt,
                            goal,
                            conversation,
                        } => {
                            entry.kind = Some(ExternalActionKind::AgentTurn);
                            entry.action.executor = Some(agent);
                            entry.action.tool_call_id = tool_call;
                            entry.action.question_id = question;
                            entry.action.parent_id = parent_attempt;
                            entry.action.goal = goal;
                            entry.action.conversation = conversation;
                        }
                        Detail::AgentTurnFinished {
                            attempt: _,
                            status,
                            reply,
                            opened_question,
                        } => {
                            entry.kind = Some(ExternalActionKind::AgentTurn);
                            entry.outcome = Some(status);
                            entry.action.agent_reply = reply;
                            entry.action.opened_question_id = opened_question;
                        }
                        Detail::PublicationStarted {
                            attempt: _,
                            publication,
                            executor,
                            goal,
                        } => {
                            entry.kind = Some(ExternalActionKind::WorkItemPublication);
                            entry.action.publication = Some(publication);
                            entry.action.executor = Some(executor);
                            entry.action.goal = goal;
                        }
                        Detail::PublicationFinished { attempt: _, status } => {
                            entry.kind = Some(ExternalActionKind::WorkItemPublication);
                            entry.outcome = Some(status);
                        }
                        Detail::WorkerQuestionReconciled {
                            attempt: _,
                            agent,
                            question,
                            parent_attempt,
                            goal,
                        } => {
                            entry.kind = Some(ExternalActionKind::WorkerReconciled);
                            entry.action.executor = Some(agent);
                            entry.action.question_id = question;
                            entry.action.parent_id = Some(parent_attempt);
                            entry.action.goal = goal;
                            entry.outcome = Some(ExternalActionStatus::Completed);
                        }
                    }
                }
                _ => {}
            }
        }
        entries.retain(|entry| entry.kind.is_some());
        Ok(entries)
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
        let open = restored.open_question.as_ref().map(|question| question.id);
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
                Some(TurnOutcome::WaitingForInput) => needs_input(action, &open),
                _ => ExternalActionStatus::OutcomeUnknown,
            },
        }
    }
}

/// The position of `attempt` among the entries, appending a new one at `seq`.
fn entry(
    entries: &mut Vec<Entry>,
    index: &mut BTreeMap<String, usize>,
    seq: RecordSeq,
    attempt: &AttemptId,
) -> usize {
    if let Some(&at) = index.get(attempt.as_str()) {
        return at;
    }
    entries.push(Entry::new(attempt.clone(), seq));
    index.insert(attempt.as_str().to_owned(), entries.len() - 1);
    entries.len() - 1
}

/// One attempt while folding: the record fields plus the outcome, which is
/// not part of the intent.
struct Entry {
    action: ExternalAction,
    kind: Option<ExternalActionKind>,
    outcome: Option<ExternalActionStatus>,
}

impl Entry {
    fn new(attempt: AttemptId, seq: RecordSeq) -> Self {
        Self {
            action: ExternalAction {
                id: attempt,
                seq,
                kind: ExternalActionKind::Turn,
                executor: None,
                tool_call_id: None,
                question_id: None,
                opened_question_id: None,
                parent_id: None,
                publication: None,
                goal: None,
                status: ExternalActionStatus::OutcomeUnknown,
                agent_reply: None,
                conversation: None,
                record_seq: seq.0,
            },
            kind: None,
            outcome: None,
        }
    }
}

impl ExternalActionAttempt {
    pub fn id(&self) -> &AttemptId {
        &self.action.id
    }

    /// The recorded intent.
    pub fn action(&self) -> &ExternalAction {
        &self.action
    }

    /// Outcomes are observational. A failed update leaves the attempt without
    /// an outcome; it cannot undo a completed turn or its independently saved
    /// history.
    pub fn finish_turn(self, status: ExternalActionStatus) {
        if let Err(error) = self.finish(status) {
            agentor_diagnostics::warn!(event = "turn_outcome_not_recorded", %error);
        }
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
        self.scope.finish(&action)
    }
}

/// The preview of a worker reply kept with the outcome; the full text stays in
/// the worker's tape.
pub fn retain_reply(text: &str) -> String {
    match text.char_indices().nth(REPLY_PREVIEW_CHARS) {
        Some((boundary, _)) => text[..boundary].to_owned(),
        None => text.to_owned(),
    }
}

/// Characters of a worker reply kept with its outcome.
pub const REPLY_PREVIEW_CHARS: usize = agentor_executor::command::WORKER_PREVIEW_CHARS;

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

fn kind_name(kind: ExternalActionKind) -> String {
    serde_json::to_value(kind)
        .ok()
        .and_then(|value| value.as_str().map(str::to_owned))
        .unwrap_or_default()
}

fn summary(action: &ExternalAction) -> String {
    let executor = action.executor.as_deref().unwrap_or_default();
    match &action.publication {
        Some(publication) => format!(
            "publish work item {} as {}",
            publication.work_item, publication.change_set
        ),
        None if action.kind == ExternalActionKind::WorkerReconciled => {
            format!("reconcile the question of worker {executor}")
        }
        None => format!("delegated worker {executor}"),
    }
}

/// A fresh attempt identity: random, safe in file names and lock names and
/// within the storage's 64-character limit.
fn new_attempt(prefix: &str) -> AttemptId {
    let mut bytes = [0u8; 16];
    let _ = getrandom::fill(&mut bytes);
    let hash = blake3::hash(&bytes).to_hex();
    AttemptId(format!("{prefix}-{}", &hash[..32]))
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
                &Payload::Turn(TurnPayload::Started(TurnStarted {
                    attempt: AttemptId::new("turn-1").expect("attempt"),
                    parent_attempt: None,
                })),
            )
            .expect("turn");
        worker
            .append(
                RecordKind::QuestionAsked,
                None,
                None,
                &Payload::Dialogue(DialoguePayload::QuestionAsked(QuestionAsked {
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
        let tape = SessionTape::new(std::sync::Arc::clone(&store), owner.clone());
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
        // `effect_started` is stored under its kind and reads back as a
        // protocol record (the effect kind field is not the payload tag).
        let stored = store
            .lock()
            .expect("store")
            .timeline(&owner, Seq(0))
            .expect("timeline");
        let kinds: Vec<_> = stored
            .records
            .iter()
            .map(|record| record.kind.as_str().to_owned())
            .collect();
        assert_eq!(
            kinds,
            [
                "team_changed",
                "effect_started",
                "team_changed",
                "effect_finished"
            ]
        );
        let records = tape.records(Seq(0)).expect("records");
        let kinds: Vec<_> = records.iter().map(|record| record.kind).collect();
        assert_eq!(
            kinds,
            [
                RecordKind::TeamChanged,
                RecordKind::EffectStarted,
                RecordKind::TeamChanged,
                RecordKind::EffectFinished
            ]
        );
        assert_eq!(retain_reply("äbcdef"), "äbcdef");
        assert_eq!(
            retain_reply(&"x".repeat(REPLY_PREVIEW_CHARS + 3)).len(),
            REPLY_PREVIEW_CHARS
        );
    }
}
