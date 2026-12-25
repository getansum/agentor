//! One conversation's tape in the environment, as the team sees it: writing
//! state and records without SQL, reading the tape as wire records, folding
//! it and reading the goal.
//!
//! The team never opens the environment on its own: the runtime hands the tape
//! over through [`crate::session::WorkerSession::tape`] and
//! [`crate::Coordination::with_tape`], sharing its environment connection.
//! The exception is [`crate::run_work_item`] (a client without a runtime),
//! which opens the environment by an explicit root. Turn records are
//! observational, but the owner reads team state and effects back after a
//! restart, so a failed write is reported as [`TapeError`].
//!
//! Record kinds and payload groups follow docs/session-event-log.md and
//! [`agentor_protocol::RecordKind`]; conversation state is cached in
//! `session_state` together with its record (docs/environment-storage.md).

use std::sync::{Arc, Mutex, MutexGuard};

use agentor_core::{GoalSnapshot, RestoredSession, project};
use agentor_protocol::{
    AttemptId, ContextPayload, DialoguePayload, GoalPayload, ModelPayload, Payload,
    PermissionPayload, QueuePayload, Record, RecordKind, RecordSeq, SessionRefWire, TasksPayload,
    TeamPayload, TitlePayload, ToolsPayload, TurnPayload, WorkflowPayload,
};
use agentor_storage::{
    ConversationId, EnvironmentError, EnvironmentRoot, EnvironmentStore, NewSessionRecord,
    NewSessionState, Seq, SessionRecord, StateKind,
};
use agentor_workspace::WorkspaceRoot;

/// The environment connection shared between the tape's owner (the runtime)
/// and the team. A clone shares the connection; writes are serialized by the
/// lock.
pub type SharedEnvironment = Arc<Mutex<EnvironmentStore>>;

/// The tape of one conversation: the environment connection and the
/// conversation's identity. A clone shares the connection; the tape of another
/// conversation of the same environment is [`Self::tape_for`].
#[derive(Clone)]
pub struct SessionTape {
    store: SharedEnvironment,
    conversation: ConversationId,
}

impl PartialEq for SessionTape {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.store, &other.store) && self.conversation == other.conversation
    }
}

/// The tape is unavailable or holds a record the team could not read. It does
/// not describe the outcome of operations: a failed state write only means the
/// state was not saved.
#[derive(Debug, thiserror::Error)]
pub enum TapeError {
    #[error(transparent)]
    Storage(#[from] EnvironmentError),
    #[error("environment store is unavailable: {0}")]
    Unavailable(String),
    #[error("invalid record on the conversation tape: {0}")]
    Record(#[from] serde_json::Error),
    #[error("conversation tape does not project: {0}")]
    Projection(String),
}

/// The state kinds the team reads and writes. The value is the wire record of
/// the Team group (`team_saved`) and of the Goal group (`goal_changed`).
pub const TEAM_STATE: &str = "team";
pub const GOAL_STATE: &str = "goal";

impl SessionTape {
    /// The shared environment store behind this tape.
    pub fn storage(&self) -> &SharedEnvironment {
        &self.store
    }

    /// Wraps the environment connection the runtime owns.
    pub fn new(store: SharedEnvironment, conversation: ConversationId) -> Self {
        Self {
            store,
            conversation,
        }
    }

    /// Opens an existing environment by an explicit root (a client without a
    /// runtime) and attaches the tape of an existing conversation. A missing
    /// environment or conversation is an error, not an empty tape.
    pub fn open(root: &EnvironmentRoot, conversation: ConversationId) -> Result<Self, TapeError> {
        let store = root.open()?;
        if store.conversation(&conversation)?.is_none() {
            return Err(EnvironmentError::UnknownConversation { id: conversation }.into());
        }
        Ok(Self::new(Arc::new(Mutex::new(store)), conversation))
    }

    /// The conversation this tape belongs to.
    pub fn conversation(&self) -> &ConversationId {
        &self.conversation
    }

    /// The conversation's identity as stored: its owner records it in
    /// `agent_started` to find the worker's tape after a restart.
    pub fn conversation_id(&self) -> &str {
        self.conversation.as_str()
    }

    /// The tape of another conversation of the same environment, if that
    /// conversation exists: the owner reaches a worker's tape by the identity
    /// in its own `agent_started` record.
    pub fn tape_for(&self, conversation: &str) -> Result<Option<Self>, TapeError> {
        let id = ConversationId::new(conversation).map_err(|_| {
            TapeError::Unavailable(format!("invalid conversation id {conversation:?}"))
        })?;
        if self.lock()?.conversation(&id)?.is_none() {
            return Ok(None);
        }
        Ok(Some(Self {
            store: Arc::clone(&self.store),
            conversation: id,
        }))
    }

    /// The working root the environment's catalog bound this conversation to:
    /// `None` for a system conversation or a vanished catalog. Only a
    /// conversation of a working root may own the team's project data.
    pub fn project_root(&self) -> Result<Option<WorkspaceRoot>, TapeError> {
        let store = self.lock()?;
        let Some(record) = store.conversation(&self.conversation)? else {
            return Err(EnvironmentError::UnknownConversation {
                id: self.conversation.clone(),
            }
            .into());
        };
        let agentor_storage::ConversationScope::Workspace { workspace, .. } = record.scope else {
            return Ok(None);
        };
        let Some(binding) = store.workspace(&workspace)? else {
            return Ok(None);
        };
        Ok(WorkspaceRoot::new(binding.canonical_path).ok())
    }

    /// The cached value of a state: the wire record (`Payload`) it was written
    /// with. `None` when the state was never written or the tape is disabled.
    pub fn state(&self, kind: &str) -> Result<Option<serde_json::Value>, TapeError> {
        let store = self.lock()?;
        let kind = StateKind::new(kind)?;
        Ok(store
            .state(&self.conversation)?
            .into_iter()
            .find(|entry| entry.kind == kind)
            .map(|entry| entry.payload))
    }

    /// Writes a state value and its tape record in one transaction; the record
    /// kind is the state kind, as for the runtime's queue and tasks. Returns
    /// the record's position.
    pub fn save_state(&self, kind: &str, payload: &Payload) -> Result<Seq, TapeError> {
        let state = || -> Result<NewSessionState, TapeError> {
            Ok(NewSessionState {
                at_ms: now_ms(),
                kind: StateKind::new(kind)?,
                attempt: None,
                parent_attempt: None,
                payload: serde_json::to_value(payload)?,
            })
        };
        let mut store = self.lock()?;
        let expected = store.session_head(&self.conversation)?.0;
        let stored = match store.put_state(&self.conversation, expected, state()?) {
            Ok(entry) => entry,
            // Another writer of the tape (a runtime turn) advanced the token:
            // take the fresh one and repeat the write with the same content.
            Err(EnvironmentError::RevisionConflict { found, .. }) => {
                store.put_state(&self.conversation, found, state()?)?
            }
            Err(error) => return Err(error.into()),
        };
        Ok(stored.seq)
    }

    /// Adds a record with its attempt and parent attempt; the storage assigns
    /// the position. Returns the record's position.
    pub fn append(
        &self,
        kind: RecordKind,
        attempt: Option<&AttemptId>,
        parent_attempt: Option<&AttemptId>,
        payload: &Payload,
    ) -> Result<Seq, TapeError> {
        self.append_value(
            kind,
            attempt,
            parent_attempt,
            serde_json::to_value(payload)?,
        )
    }

    /// Adds a record whose payload is already a wire value; see [`Self::append`].
    pub fn append_value(
        &self,
        kind: RecordKind,
        attempt: Option<&AttemptId>,
        parent_attempt: Option<&AttemptId>,
        payload: serde_json::Value,
    ) -> Result<Seq, TapeError> {
        let record = || -> Result<NewSessionRecord, TapeError> {
            Ok(NewSessionRecord {
                at_ms: now_ms(),
                kind: storage_kind(kind),
                attempt: attempt.map(storage_attempt).transpose()?,
                parent_attempt: parent_attempt.map(storage_attempt).transpose()?,
                payload: payload.clone(),
            })
        };
        let mut store = self.lock()?;
        let expected = store.session_head(&self.conversation)?.0;
        let stored = match store.append_record(&self.conversation, expected, record()?) {
            Ok(record) => record,
            // Another writer advanced the tape: take the fresh token and
            // retry once with the same attempt links.
            Err(EnvironmentError::RevisionConflict { found, .. }) => {
                store.append_record(&self.conversation, found, record()?)?
            }
            Err(error) => return Err(error.into()),
        };
        Ok(stored.seq)
    }

    /// The tape's wire records after `after_seq`, with the attempt links from
    /// the storage columns. Records of an unknown kind or group are skipped.
    pub fn records(&self, after: Seq) -> Result<Vec<Record>, TapeError> {
        let timeline = self.lock()?.timeline(&self.conversation, after)?;
        Ok(timeline
            .records
            .iter()
            .filter_map(|record| wire(record, self.conversation.as_str()))
            .collect())
    }

    /// Folds the tape: history, goal, open question and the state of an
    /// interrupted turn — what the runtime restores from the tape.
    pub fn restore(&self) -> Result<RestoredSession, TapeError> {
        let records = self.records(Seq(0))?;
        project(&records)
            .map(|projection| projection.restore())
            .map_err(|error| TapeError::Projection(error.to_string()))
    }

    /// The conversation's active goal: the cached `goal` state, else the last
    /// `goal_changed` record. `None` when no goal is set.
    pub fn goal(&self) -> Result<Option<GoalSnapshot>, TapeError> {
        if let Some(value) = self.saved_value(GOAL_STATE)? {
            return Ok(Some(serde_json::from_value(value)?));
        }
        for record in self.records(Seq(0))? {
            if let Payload::Goal(GoalPayload::Changed(changed)) = record.payload {
                return Ok(Some(serde_json::from_value(changed.goal)?));
            }
        }
        Ok(None)
    }

    /// The saved value of a state: the `state` of a `team_saved` record or the
    /// `goal` of a `goal_changed` record. `None` when it was never written.
    pub fn saved_value(&self, kind: &str) -> Result<Option<serde_json::Value>, TapeError> {
        let Some(value) = self.state(kind)? else {
            return Ok(None);
        };
        let payload: Payload = serde_json::from_value(value)?;
        Ok(match payload {
            Payload::Team(TeamPayload::Saved(saved)) => Some(saved.state),
            Payload::Goal(GoalPayload::Changed(changed)) => Some(changed.goal),
            _ => None,
        })
    }

    fn lock(&self) -> Result<MutexGuard<'_, EnvironmentStore>, TapeError> {
        self.store
            .lock()
            .map_err(|_| TapeError::Unavailable("environment store lock poisoned".into()))
    }
}

/// Converts a stored record to its wire form: the payload is decoded by its
/// group. State record kinds (`queue`, `team`, `goal`) are not record kinds of
/// the protocol catalog and are recovered from the payload; other records
/// carry their kind.
fn wire(record: &SessionRecord, conversation: &str) -> Option<Record> {
    let payload: Payload = serde_json::from_value(record.payload.clone()).ok()?;
    let kind = serde_json::from_value::<RecordKind>(serde_json::Value::String(
        record.kind.as_str().to_owned(),
    ))
    .ok()
    .or_else(|| state_record_kind(&payload))?;
    Some(Record {
        session: SessionRefWire {
            conversation: conversation.to_owned(),
            seq: RecordSeq(record.seq.0),
        },
        at_ms: record.at_ms,
        kind,
        attempt: record
            .attempt
            .as_ref()
            .map(|id| AttemptId(id.as_str().to_owned())),
        parent_attempt: record
            .parent_attempt
            .as_ref()
            .map(|id| AttemptId(id.as_str().to_owned())),
        payload,
    })
}

fn state_record_kind(payload: &Payload) -> Option<RecordKind> {
    Some(match payload {
        Payload::Queue(QueuePayload::Queued(_)) => RecordKind::CommandQueued,
        Payload::Queue(QueuePayload::Edited(_)) => RecordKind::CommandEdited,
        Payload::Queue(QueuePayload::Removed(_)) => RecordKind::CommandRemoved,
        Payload::Queue(QueuePayload::Dispatched(_)) => RecordKind::CommandDispatched,
        Payload::Queue(QueuePayload::Cancelled(_)) => RecordKind::CommandCancelled,
        Payload::Tasks(TasksPayload::Saved(_)) => RecordKind::TasksSaved,
        Payload::Tasks(TasksPayload::Interrupted(_)) => RecordKind::TaskInterrupted,
        Payload::Goal(GoalPayload::Changed(_)) => RecordKind::GoalChanged,
        Payload::Team(TeamPayload::Saved(_)) => RecordKind::TeamSaved,
        Payload::Team(TeamPayload::Changed(_)) => RecordKind::TeamChanged,
        Payload::Title(TitlePayload::Changed(_)) => RecordKind::TitleChanged,
        Payload::Context(ContextPayload::ContinuationUsed(_)) => RecordKind::ContinuationUsed,
        Payload::Context(ContextPayload::CompactionInstalled(_)) => RecordKind::CompactionInstalled,
        Payload::Context(ContextPayload::CompactionCleared(_)) => RecordKind::CompactionCleared,
        Payload::Context(ContextPayload::SettingsChanged(_)) => RecordKind::SettingsChanged,
        Payload::Context(ContextPayload::SkillsChanged(_)) => RecordKind::SkillsChanged,
        Payload::Context(ContextPayload::ContextReported(_)) => RecordKind::ContextReported,
        Payload::Context(ContextPayload::ProjectMemoryChanged(_)) => {
            RecordKind::ProjectMemoryChanged
        }
        Payload::Dialogue(DialoguePayload::UserMessage(_)) => RecordKind::UserMessage,
        Payload::Dialogue(DialoguePayload::SteeringAdmitted(_)) => RecordKind::SteeringAdmitted,
        Payload::Dialogue(DialoguePayload::QuestionAsked(_)) => RecordKind::QuestionAsked,
        Payload::Dialogue(DialoguePayload::QuestionAnswered(_)) => RecordKind::QuestionAnswered,
        Payload::Turn(TurnPayload::Started(_)) => RecordKind::TurnStarted,
        Payload::Turn(TurnPayload::Ended(_)) => RecordKind::TurnEnded,
        Payload::Model(ModelPayload::TextDelta(_)) => RecordKind::AssistantText,
        Payload::Model(ModelPayload::ReasoningDelta(_)) => RecordKind::AssistantReasoning,
        Payload::Model(ModelPayload::StepCompleted(_)) => RecordKind::AssistantMessage,
        Payload::Tools(ToolsPayload::Call(_)) => RecordKind::ToolCall,
        Payload::Tools(ToolsPayload::Result(_)) => RecordKind::ToolResult,
        Payload::Permission(PermissionPayload::Requested(_)) => RecordKind::PermissionRequested,
        Payload::Permission(PermissionPayload::Decided(_)) => RecordKind::PermissionDecided,
        Payload::Workflow(WorkflowPayload::Changed(_)) => RecordKind::WorkflowChanged,
        Payload::Effect(_) | Payload::Agents(_) => return None,
        _ => return None,
    })
}

fn storage_kind(kind: RecordKind) -> agentor_storage::RecordKind {
    agentor_storage::RecordKind::new(kind.as_str())
        .unwrap_or_else(|error| panic!("protocol record kind {kind}: {error}"))
}

fn storage_attempt(attempt: &AttemptId) -> Result<agentor_storage::AttemptId, TapeError> {
    Ok(agentor_storage::AttemptId::new(attempt.as_str())?)
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_millis() as i64)
}

/// An environment with an owner conversation bound to a workspace and a
/// system conversation for a worker, for the crate's tests.
#[cfg(test)]
pub(crate) mod fixture {
    use super::*;
    use agentor_storage::{ConversationScope, GitContext, ProjectId, WorkspaceId};

    pub fn environment() -> (tempfile::TempDir, SharedEnvironment, ConversationId) {
        let directory = tempfile::tempdir().expect("tempdir");
        let mut store = EnvironmentRoot::at(directory.path().join("environment"))
            .initialize()
            .expect("environment");
        let project = store
            .create_project(ProjectId::new("project").expect("id"), "Project", 0)
            .expect("project");
        let workspace = directory.path().join("workspace");
        std::fs::create_dir_all(&workspace).expect("workspace directory");
        let workspace = store
            .register_workspace(
                &project.id,
                WorkspaceId::new("workspace").expect("id"),
                &workspace.canonicalize().expect("canonical"),
                0,
            )
            .expect("workspace");
        let conversation = ConversationId::new("owner").expect("id");
        store
            .create_conversation(
                conversation.clone(),
                ConversationScope::Workspace {
                    workspace: workspace.workspace,
                    git: GitContext::None,
                },
                None,
                0,
            )
            .expect("conversation");
        let worker = ConversationId::new("worker").expect("id");
        store
            .create_conversation(worker, ConversationScope::System, None, 0)
            .expect("worker conversation");
        (directory, Arc::new(Mutex::new(store)), conversation)
    }
}

#[cfg(test)]
mod tests {
    use super::fixture::environment;
    use super::*;
    use agentor_protocol::{EffectFinished, EffectPayload, EffectStarted, GoalChanged};

    #[test]
    fn state_and_goal_survive_reopening_the_tape() {
        let (_directory, store, conversation) = environment();
        let tape = SessionTape::new(Arc::clone(&store), conversation.clone());
        assert_eq!(tape.goal().expect("goal"), None);
        assert_eq!(tape.saved_value(TEAM_STATE).expect("team"), None);

        let goal = GoalSnapshot {
            id: agentor_core::GoalId(7),
            revision: agentor_core::GoalRevision(2),
            spec: agentor_core::GoalSpec {
                outcome: "Ship it".into(),
                constraints: Vec::new(),
            },
            status: agentor_core::GoalStatus::Active,
            verification: None,
            assignment: None,
            checks_after: None,
            progress: Vec::new(),
            plan_progress: Vec::new(),
        };
        tape.save_state(
            GOAL_STATE,
            &Payload::Goal(GoalPayload::Changed(GoalChanged {
                goal: serde_json::to_value(&goal).expect("goal"),
            })),
        )
        .expect("goal saved");
        tape.save_state(
            TEAM_STATE,
            &Payload::Team(TeamPayload::Saved(agentor_protocol::TeamSaved {
                state: serde_json::json!({"id": "local"}),
            })),
        )
        .expect("team saved");
        let reopened = SessionTape::new(store, conversation);
        assert_eq!(reopened.goal().expect("goal"), Some(goal));
        assert_eq!(
            reopened.saved_value(TEAM_STATE).expect("team"),
            Some(serde_json::json!({"id": "local"}))
        );
    }

    #[test]
    fn records_carry_attempts_and_project_binding() {
        let (_directory, store, conversation) = environment();
        let tape = SessionTape::new(Arc::clone(&store), conversation);
        let attempt = AttemptId::new("agent-1").expect("attempt");
        tape.append(
            RecordKind::EffectStarted,
            Some(&attempt),
            None,
            &Payload::Effect(EffectPayload::Started(EffectStarted {
                attempt: attempt.clone(),
                kind: "agent_turn".into(),
                summary: "worker one".into(),
            })),
        )
        .expect("effect");
        tape.append_value(
            RecordKind::AgentStarted,
            Some(&attempt),
            None,
            serde_json::json!({
                "group": "agents",
                "payload": {"kind": "started", "agent_id": "one", "conversation": "worker"}
            }),
        )
        .expect("agent");
        tape.append(
            RecordKind::EffectFinished,
            Some(&attempt),
            None,
            &Payload::Effect(EffectPayload::Finished(EffectFinished {
                attempt: attempt.clone(),
                status: agentor_protocol::ExternalActionStatus::Completed,
            })),
        )
        .expect("outcome");
        let records = tape.records(Seq(0)).expect("records");
        assert_eq!(
            records.iter().map(|record| record.kind).collect::<Vec<_>>(),
            [
                RecordKind::EffectStarted,
                RecordKind::AgentStarted,
                RecordKind::EffectFinished
            ]
        );
        assert_eq!(records[0].attempt, Some(attempt.clone()));
        assert_eq!(records[0].session.conversation, "owner");
        assert!(matches!(
            &records[0].payload,
            Payload::Effect(EffectPayload::Started(started)) if started.kind == "agent_turn"
        ));
        assert!(
            tape.records(Seq(records[2].session.seq.0))
                .expect("tail")
                .is_empty()
        );
        assert!(
            tape.tape_for("worker").expect("worker tape").is_some()
                && tape.tape_for("missing").expect("lookup").is_none()
        );
        assert!(
            tape.tape_for("worker")
                .expect("worker tape")
                .expect("worker")
                .project_root()
                .expect("root")
                .is_none()
        );
        assert!(tape.project_root().expect("root").is_some());
    }

    #[test]
    fn restore_folds_the_worker_tape() {
        let (_directory, store, conversation) = environment();
        let tape = SessionTape::new(store, conversation);
        tape.append(
            RecordKind::TurnStarted,
            None,
            None,
            &Payload::Turn(TurnPayload::Started(agentor_protocol::TurnStarted {
                attempt: AttemptId::new("turn-1").expect("attempt"),
                parent_attempt: None,
            })),
        )
        .expect("turn");
        let restored = tape.restore().expect("restored");
        assert_eq!(
            restored.interrupted,
            Some(agentor_core::InterruptedTurn::OutcomeUnknown)
        );
    }
}
