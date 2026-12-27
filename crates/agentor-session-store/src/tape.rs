//! One conversation's tape in the environment: writing state and records
//! without SQL, reading the tape as wire records, folding it and reading the
//! goal.
//!
//! The runtime owns the environment connection and hands tapes to the
//! components that write to the conversation (the turn, tools, the team).
//! A client without a runtime opens the environment by an explicit root with
//! [`SessionTape::open`]. The tape is the saved state of the conversation, so
//! a failed write is reported as [`TapeError`].
//!
//! Record kinds and payload groups follow docs/session-event-log.md and
//! [`agentor_protocol::RecordKind`]; conversation state is cached in
//! `session_state` together with its record (docs/environment-storage.md).

use std::{
    collections::BTreeMap,
    sync::{Arc, LockResult, Mutex, MutexGuard},
};

use agentor_core::{CompactionSnapshot, GoalSnapshot, RestoredSession, project};
use agentor_protocol::{
    AttemptId, CompactionCleared, CompactionInstalled, ContextPayload, DialoguePayload,
    GoalChanged, GoalPayload, MemoryPayload, ModelPayload, Payload, QueuePayload, Record,
    RecordKind, RecordSeq, SessionRefWire, TasksPayload, TeamPayload, ToolsPayload, TurnPayload,
    WorkflowPayload,
};
use agentor_storage::{
    ConversationId, ConversationScope, EnvironmentError, EnvironmentRoot, EnvironmentStore,
    NewSessionEntry, NewSessionRecord, NewSessionState, Seq, SessionRecord, StateKind,
};
use agentor_workspace::WorkspaceRoot;
use tokio::sync::watch;

/// One process's connection to the environment, shared by every tape it
/// writes: the runtime, its turns, tools and the team. A clone shares the
/// connection; writes are serialized by the lock. It also carries the
/// in-process notifications of each conversation's new records, so a
/// subscriber sees the writes of every holder of the same connection.
#[derive(Clone)]
pub struct SharedEnvironment(Arc<Connection>);

struct Connection {
    store: Mutex<EnvironmentStore>,
    /// The position of the latest record written through this connection, by
    /// conversation; `None` until the first write.
    heads: Mutex<BTreeMap<String, watch::Sender<Option<Seq>>>>,
}

impl SharedEnvironment {
    pub fn new(store: EnvironmentStore) -> Self {
        Self(Arc::new(Connection {
            store: Mutex::new(store),
            heads: Mutex::default(),
        }))
    }

    /// The store, for the catalog and for reads the tape does not cover.
    pub fn lock(&self) -> LockResult<MutexGuard<'_, EnvironmentStore>> {
        self.0.store.lock()
    }

    fn head(&self, conversation: &ConversationId) -> Option<watch::Sender<Option<Seq>>> {
        let mut heads = self.0.heads.lock().ok()?;
        Some(
            heads
                .entry(conversation.as_str().to_owned())
                .or_insert_with(|| watch::channel(None).0)
                .clone(),
        )
    }
}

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
        Arc::ptr_eq(&self.store.0, &other.store.0) && self.conversation == other.conversation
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
    #[error("the {kind} record #{seq} of the conversation cannot be read")]
    Unreadable { kind: String, seq: u64 },
    #[error("conversation tape does not project: {0}")]
    Projection(String),
    /// Another holder of the conversation saved the state after this one
    /// read it: writing would discard that change.
    #[error("the saved {0} state was changed by another session")]
    StaleState(String),
}

/// The state kinds the team reads and writes. The value is the wire record of
/// the Team group (`team_saved`) and of the Goal group (`goal_changed`).
pub const TEAM_STATE: &str = "team";
pub const GOAL_STATE: &str = "goal";
/// The editable input queue ([`crate::PendingInput`]).
pub(crate) const INPUT_STATE: &str = "input";
/// Follow-ups a desktop client queued; their form belongs to that client.
pub const FOLLOW_UPS_STATE: &str = "follow_ups";
/// The command admitted or waiting for the next turn.
pub const QUEUE_STATE: &str = "queue";
/// The tasks of the running client, as last seen.
pub const TASKS_STATE: &str = "tasks";
/// The settings the session was last saved with; their form belongs to the
/// client ([`crate::SessionCatalog`]).
pub(crate) const SETTINGS_STATE: &str = "settings";

/// Every state this version writes. A state record names its state instead of
/// a protocol record kind.
const STATES: [&str; 7] = [
    TEAM_STATE,
    GOAL_STATE,
    INPUT_STATE,
    FOLLOW_UPS_STATE,
    QUEUE_STATE,
    TASKS_STATE,
    SETTINGS_STATE,
];

/// One element of an atomic batch: a record, or a state written with its
/// record.
#[derive(Clone, Debug)]
pub struct TapeEntry(pub(crate) NewSessionEntry);

impl TapeEntry {
    pub fn record(
        kind: RecordKind,
        attempt: Option<&AttemptId>,
        parent_attempt: Option<&AttemptId>,
        payload: &Payload,
    ) -> Result<Self, TapeError> {
        Ok(Self(NewSessionEntry::Record(NewSessionRecord {
            at_ms: now_ms(),
            kind: storage_kind(kind),
            attempt: attempt.map(storage_attempt).transpose()?,
            parent_attempt: parent_attempt.map(storage_attempt).transpose()?,
            payload: serde_json::to_value(payload)?,
        })))
    }

    pub fn state(
        kind: &str,
        attempt: Option<&AttemptId>,
        parent_attempt: Option<&AttemptId>,
        payload: &Payload,
    ) -> Result<Self, TapeError> {
        Ok(Self(NewSessionEntry::State(NewSessionState {
            at_ms: now_ms(),
            kind: StateKind::new(kind)?,
            attempt: attempt.map(storage_attempt).transpose()?,
            parent_attempt: parent_attempt.map(storage_attempt).transpose()?,
            payload: serde_json::to_value(payload)?,
        })))
    }

    /// A part of a copied dialogue, which belongs to no attempt of its new
    /// conversation.
    pub fn dialogue(payload: &Payload) -> Result<Self, TapeError> {
        let kind = match payload {
            Payload::Dialogue(DialoguePayload::SteeringAdmitted(_)) => RecordKind::SteeringAdmitted,
            Payload::Dialogue(DialoguePayload::ReplyEdited(_)) => RecordKind::ReplyEdited,
            Payload::Context(ContextPayload::CompactionInstalled(_)) => {
                RecordKind::CompactionInstalled
            }
            Payload::Context(ContextPayload::CompactionCleared(_)) => RecordKind::CompactionCleared,
            Payload::Dialogue(_) => RecordKind::UserMessage,
            Payload::Model(ModelPayload::StepCompleted(_)) => RecordKind::AssistantMessage,
            Payload::Tools(ToolsPayload::Call(_)) => RecordKind::ToolCall,
            Payload::Tools(_) => RecordKind::ToolResult,
            _ => RecordKind::ContinuationUsed,
        };
        Self::record(kind, None, None, payload)
    }

    /// The conversation's goal, as [`SessionTape::goal`] reads it.
    pub fn goal(goal: &GoalSnapshot, attempt: Option<&AttemptId>) -> Result<Self, TapeError> {
        let goal = serde_json::to_value(goal)?;
        Self::state(
            GOAL_STATE,
            attempt,
            None,
            &Payload::Goal(GoalPayload::Changed(GoalChanged { goal })),
        )
    }

    /// The summary now standing for the older history, or its removal.
    pub fn compaction(
        summary: Option<&CompactionSnapshot>,
        attempt: Option<&AttemptId>,
    ) -> Result<Self, TapeError> {
        let (kind, payload) = match summary {
            Some(summary) => (
                RecordKind::CompactionInstalled,
                ContextPayload::CompactionInstalled(CompactionInstalled {
                    covered_messages: summary.covered_messages as u64,
                    summary: summary.summary.clone(),
                }),
            ),
            None => (
                RecordKind::CompactionCleared,
                ContextPayload::CompactionCleared(CompactionCleared {}),
            ),
        };
        Self::record(kind, attempt, None, &Payload::Context(payload))
    }
}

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
        Ok(Self::new(SharedEnvironment::new(store), conversation))
    }

    /// The tape of the session `session` working in `root`, created on first
    /// use. A session's name is its identity within one working root: the
    /// root is registered in the catalog as a project's working root, and the
    /// session's conversation is bound to it and to `git`, so the same name
    /// in another root is another conversation. An existing session is
    /// attached as it is.
    pub fn in_workspace(
        store: SharedEnvironment,
        session: &agentor_storage::SessionId,
        root: &WorkspaceRoot,
        git: agentor_storage::GitContext,
    ) -> Result<Self, TapeError> {
        let catalog = crate::SessionCatalog::open(store, root, git).map_err(unwrap_catalog)?;
        let entry = catalog.named(session).map_err(unwrap_catalog)?;
        Ok(catalog.tape(&entry))
    }

    /// The tape of the saved session `session` of the working root `root`.
    /// `None` when the environment has no such session; nothing is created.
    pub fn of_session(
        environment: &EnvironmentRoot,
        session: &agentor_storage::SessionId,
        root: &WorkspaceRoot,
    ) -> Result<Option<Self>, TapeError> {
        Self::find(SharedEnvironment::new(environment.open()?), session, root)
    }

    /// [`Self::of_session`] over an already open environment.
    pub fn find(
        store: SharedEnvironment,
        session: &agentor_storage::SessionId,
        root: &WorkspaceRoot,
    ) -> Result<Option<Self>, TapeError> {
        let conversation = {
            let catalog = store.lock().map_err(|_| poisoned())?;
            let Some(binding) = catalog.workspace_by_path(root.as_path())? else {
                return Ok(None);
            };
            catalog.session(&binding.workspace, session)?
        };
        Ok(conversation.map(|record| Self::new(store, record.id)))
    }

    /// The tape of a conversation that is not saved. It is written, read and
    /// followed like any other; nothing of it outlives its holders.
    pub fn in_memory() -> Result<Self, TapeError> {
        let mut store = EnvironmentStore::in_memory()?;
        let conversation = ConversationId::new("unsaved")?;
        store.create_conversation(
            conversation.clone(),
            ConversationScope::System,
            None,
            now_ms(),
        )?;
        Ok(Self::new(SharedEnvironment::new(store), conversation))
    }

    /// Whether the conversation outlives the process.
    pub fn is_saved(&self) -> bool {
        self.lock().is_ok_and(|store| store.root().is_some())
    }

    /// The environment this tape is stored in: its objects hold the large
    /// attachments the records refer to.
    pub fn root(&self) -> Result<EnvironmentRoot, TapeError> {
        self.lock()?.root().cloned().ok_or_else(|| {
            TapeError::Unavailable("an unsaved conversation has no stored objects".into())
        })
    }

    /// Takes exclusive ownership of the conversation across processes. The OS
    /// releases it when the lock is dropped or the process dies. A
    /// conversation owned by another client is
    /// [`EnvironmentError::ConversationBusy`].
    pub fn acquire(&self) -> Result<agentor_storage::ConversationLock, TapeError> {
        Ok(self.lock()?.acquire_conversation(&self.conversation)?)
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
            store: self.store.clone(),
            conversation: id,
        }))
    }

    /// The name of the session this tape belongs to, within its working
    /// root. `None` for a conversation that is not a session (a worker's).
    pub fn session_name(&self) -> Result<Option<String>, TapeError> {
        Ok(self.record()?.session)
    }

    /// The tape of the session `session` of the same working root as this
    /// one, if it exists.
    pub fn session(&self, session: &agentor_storage::SessionId) -> Result<Option<Self>, TapeError> {
        let agentor_storage::ConversationScope::Workspace { workspace, .. } = self.record()?.scope
        else {
            return Ok(None);
        };
        Ok(self
            .lock()?
            .session(&workspace, session)?
            .map(|record| Self::new(self.store.clone(), record.id)))
    }

    /// The sessions of the same working root as this one, most recently
    /// active first. Empty for a conversation without a working root.
    pub fn project_sessions(&self) -> Result<Vec<String>, TapeError> {
        let agentor_storage::ConversationScope::Workspace { workspace, .. } = self.record()?.scope
        else {
            return Ok(Vec::new());
        };
        Ok(self
            .lock()?
            .conversations(agentor_storage::ConversationFilter::Workspace(&workspace))?
            .into_iter()
            .filter_map(|conversation| conversation.session)
            .collect())
    }

    /// The catalog entry of this tape's conversation.
    fn record(&self) -> Result<agentor_storage::ConversationRecord, TapeError> {
        self.lock()?
            .conversation(&self.conversation)?
            .ok_or_else(|| {
                EnvironmentError::UnknownConversation {
                    id: self.conversation.clone(),
                }
                .into()
            })
    }

    /// The tape of a worker this conversation owns, created on first use.
    /// The worker's conversation is derived from the owner's conversation and
    /// the worker's instance: a reopened worker continues the same tape, and
    /// workers of different owners never share one. It is a system
    /// conversation: the owner, not the working root's catalog, leads to it.
    pub fn worker(&self, agent: &str) -> Result<Self, TapeError> {
        let id = self.worker_id(agent)?;
        let mut store = self.lock()?;
        if store.conversation(&id)?.is_none() {
            store.create_conversation(id.clone(), ConversationScope::System, None, now_ms())?;
        }
        drop(store);
        Ok(Self {
            store: self.store.clone(),
            conversation: id,
        })
    }

    /// Looks up an existing worker without creating a conversation on reopen.
    pub fn existing_worker(&self, agent: &str) -> Result<Option<Self>, TapeError> {
        self.tape_for(self.worker_id(agent)?.as_str())
    }

    fn worker_id(&self, agent: &str) -> Result<ConversationId, TapeError> {
        let key = serde_json::to_vec(&(self.conversation.as_str(), agent))?;
        let digest = blake3::hash(&key).to_hex();
        Ok(ConversationId::new(format!("agent-{}", &digest[..40]))?)
    }

    /// The working root the environment's catalog bound this conversation to:
    /// `None` for a system conversation or a vanished catalog. Only a
    /// conversation of a working root may own the team's project data.
    pub fn project_root(&self) -> Result<Option<WorkspaceRoot>, TapeError> {
        let agentor_storage::ConversationScope::Workspace { workspace, .. } = self.record()?.scope
        else {
            return Ok(None);
        };
        let store = self.lock()?;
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

    /// The cached value of a state with the position of the record that
    /// wrote it. The position identifies the version a holder has seen.
    pub fn state_at(&self, kind: &str) -> Result<Option<(Seq, serde_json::Value)>, TapeError> {
        let store = self.lock()?;
        let kind = StateKind::new(kind)?;
        Ok(store
            .state(&self.conversation)?
            .into_iter()
            .find(|entry| entry.kind == kind)
            .map(|entry| (entry.seq, entry.payload)))
    }

    /// Writes a batch in one transaction: either every entry is on the tape or
    /// none is. Returns the position of the last entry.
    pub fn commit(&self, entries: &[TapeEntry]) -> Result<Seq, TapeError> {
        self.write(entries, |_| Ok(()))
    }

    /// [`Self::commit`] that `check` may refuse. The check reads the store at
    /// the revision the batch is written at; when another writer advances the
    /// tape in between, the check runs again on the fresh state.
    fn write(
        &self,
        entries: &[TapeEntry],
        mut check: impl FnMut(&EnvironmentStore) -> Result<(), TapeError>,
    ) -> Result<Seq, TapeError> {
        let entries: Vec<_> = entries.iter().map(|entry| entry.0.clone()).collect();
        let mut store = self.lock()?;
        let positions = loop {
            let expected = store.session_head(&self.conversation)?.0;
            check(&store)?;
            match store.commit(&self.conversation, expected, &entries) {
                Ok(positions) => break positions,
                Err(EnvironmentError::RevisionConflict { .. }) => continue,
                Err(error) => return Err(error.into()),
            }
        };
        let last = match positions.last() {
            Some(last) => *last,
            None => return Ok(store.session_head(&self.conversation)?.1),
        };
        drop(store);
        Ok(self.wrote(last))
    }

    /// Replaces a state its holder has read: `seen` is the position of the
    /// version it read, `None` when it read none. A version saved since by
    /// another holder is kept and the write fails with
    /// [`TapeError::StaleState`]; other records of the tape do not conflict.
    /// Returns the position of the new version.
    pub fn replace_state(
        &self,
        kind: &str,
        seen: Option<Seq>,
        payload: &Payload,
    ) -> Result<Seq, TapeError> {
        self.replace_state_with(kind, seen, payload, &[])
    }

    /// [`Self::replace_state`] after `records`, in the same transaction.
    pub fn replace_state_with(
        &self,
        kind: &str,
        seen: Option<Seq>,
        payload: &Payload,
        records: &[TapeEntry],
    ) -> Result<Seq, TapeError> {
        let state_kind = StateKind::new(kind)?;
        let mut entries = records.to_vec();
        entries.push(TapeEntry::state(kind, None, None, payload)?);
        self.write(&entries, |store| {
            let current = store
                .state(&self.conversation)?
                .into_iter()
                .find(|entry| entry.kind == state_kind)
                .map(|entry| entry.seq);
            if current == seen {
                Ok(())
            } else {
                Err(TapeError::StaleState(kind.to_owned()))
            }
        })
    }

    /// Writes a state value and its tape record in one transaction; the record
    /// kind is the state kind, as for the runtime's queue and tasks. Returns
    /// the record's position.
    pub fn save_state(&self, kind: &str, payload: &Payload) -> Result<Seq, TapeError> {
        self.save_state_linked(kind, None, None, payload)
    }

    /// [`Self::save_state`] for a state written by an attempt.
    pub fn save_state_linked(
        &self,
        kind: &str,
        attempt: Option<&AttemptId>,
        parent_attempt: Option<&AttemptId>,
        payload: &Payload,
    ) -> Result<Seq, TapeError> {
        self.commit(&[TapeEntry::state(kind, attempt, parent_attempt, payload)?])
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
        self.commit(&[TapeEntry::record(kind, attempt, parent_attempt, payload)?])
    }

    /// Writes a batch only if `check` accepts the tape's records as they are
    /// at the moment of writing: a concurrent writer makes the check run
    /// again instead of invalidating it.
    pub fn commit_checked(
        &self,
        entries: &[TapeEntry],
        mut check: impl FnMut(&[Record]) -> Result<(), TapeError>,
    ) -> Result<Seq, TapeError> {
        self.write(entries, |store| {
            let timeline = store.timeline(&self.conversation, Seq(0))?;
            check(&self.wire_records(&timeline.records)?)
        })
    }

    /// Up to `limit` records before `before`, in tape order.
    pub fn records_before(&self, before: Seq, limit: u32) -> Result<Vec<Record>, TapeError> {
        let records = self
            .lock()?
            .timeline_before(&self.conversation, before, limit)?;
        self.wire_records(&records)
    }

    /// The records of the given kinds after `after`, without reading the rest
    /// of the tape.
    pub fn records_of(&self, after: Seq, kinds: &[RecordKind]) -> Result<Vec<Record>, TapeError> {
        let kinds: Vec<_> = kinds.iter().map(|kind| kind.as_str()).collect();
        let records = self.lock()?.records_of(&self.conversation, after, &kinds)?;
        self.wire_records(&records)
    }

    /// The position of the latest record.
    pub fn head(&self) -> Result<Seq, TapeError> {
        Ok(self.lock()?.session_head(&self.conversation)?.1)
    }

    pub(crate) fn wire_records(&self, records: &[SessionRecord]) -> Result<Vec<Record>, TapeError> {
        records
            .iter()
            .filter_map(|record| wire(record, self.conversation.as_str()).transpose())
            .collect()
    }

    /// The position of the latest record written through this environment
    /// connection, as it moves.
    pub(crate) fn watch_head(&self) -> Result<watch::Receiver<Option<Seq>>, TapeError> {
        Ok(self
            .store
            .head(&self.conversation)
            .ok_or_else(poisoned)?
            .subscribe())
    }

    /// The whole tape after `after` as stored, with the token of concurrent
    /// access.
    pub fn timeline(&self, after: Seq) -> Result<agentor_storage::SessionTimeline, TapeError> {
        Ok(self.lock()?.timeline(&self.conversation, after)?)
    }

    /// Tells the subscribers that the tape moved to `seq`.
    fn wrote(&self, seq: Seq) -> Seq {
        if let Some(head) = self.store.head(&self.conversation) {
            head.send_replace(Some(seq));
        }
        seq
    }

    /// The tape's wire records after `after_seq`, with the attempt links from
    /// the storage columns. Records of an unknown kind or group are skipped.
    pub fn records(&self, after: Seq) -> Result<Vec<Record>, TapeError> {
        let timeline = self.lock()?.timeline(&self.conversation, after)?;
        self.wire_records(&timeline.records)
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
        let last =
            self.records(Seq(0))?
                .into_iter()
                .rev()
                .find_map(|record| match record.payload {
                    Payload::Goal(GoalPayload::Changed(changed)) => Some(changed.goal),
                    _ => None,
                });
        Ok(last.map(serde_json::from_value).transpose()?)
    }

    /// The saved value of a state without its record. `None` when it was
    /// never written.
    pub fn saved_value(&self, kind: &str) -> Result<Option<serde_json::Value>, TapeError> {
        Ok(self.saved_value_at(kind)?.map(|(_, value)| value))
    }

    /// [`Self::saved_value`] with the version for [`Self::replace_state`].
    pub fn saved_value_at(
        &self,
        kind: &str,
    ) -> Result<Option<(Seq, serde_json::Value)>, TapeError> {
        let Some((seq, value)) = self.state_at(kind)? else {
            return Ok(None);
        };
        let value = match serde_json::from_value(value)? {
            Payload::Team(TeamPayload::Saved(saved)) => saved.state,
            Payload::Goal(GoalPayload::Changed(changed)) => changed.goal,
            Payload::Queue(
                QueuePayload::InputSaved(saved) | QueuePayload::FollowUpsSaved(saved),
            ) => saved.state,
            _ => return Ok(None),
        };
        Ok(Some((seq, value)))
    }

    fn lock(&self) -> Result<MutexGuard<'_, EnvironmentStore>, TapeError> {
        self.store.lock().map_err(|_| poisoned())
    }
}

/// Opening a catalog or a named session fails only in the environment.
fn unwrap_catalog(error: crate::CatalogError) -> TapeError {
    match error {
        crate::CatalogError::Tape(error) => error,
        error => TapeError::Unavailable(error.to_string()),
    }
}

pub(crate) fn poisoned() -> TapeError {
    TapeError::Unavailable("environment store lock poisoned".into())
}

/// Converts a stored record to its wire form: the payload is decoded by its
/// group. State record kinds (`queue`, `team`, `goal`) are not record kinds of
/// the protocol catalog and are recovered from the payload; other records
/// carry their kind. A kind this version does not know is skipped, as the
/// protocol allows; a known record that cannot be read is an error, because a
/// dialogue restored without it would silently be another dialogue.
fn wire(record: &SessionRecord, conversation: &str) -> Result<Option<Record>, TapeError> {
    let kind = serde_json::from_value::<RecordKind>(serde_json::Value::String(
        record.kind.as_str().to_owned(),
    ))
    .ok();
    let payload = match serde_json::from_value::<Payload>(record.payload.clone()) {
        Ok(payload) => payload,
        Err(_) if kind.is_none() && !STATES.contains(&record.kind.as_str()) => return Ok(None),
        Err(error) => {
            // The decoder's message can quote the record: keep it out of errors.
            agentor_diagnostics::warn!(event = "record_unreadable", category = ?error.classify());
            return Err(TapeError::Unreadable {
                kind: record.kind.as_str().to_owned(),
                seq: record.seq.0,
            });
        }
    };
    let Some(kind) = kind.or_else(|| state_record_kind(&payload)) else {
        return Ok(None);
    };
    Ok(Some(Record {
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
    }))
}

fn state_record_kind(payload: &Payload) -> Option<RecordKind> {
    Some(match payload {
        Payload::Queue(QueuePayload::Queued(_)) => RecordKind::CommandQueued,
        Payload::Queue(QueuePayload::Edited(_)) => RecordKind::CommandEdited,
        Payload::Queue(QueuePayload::Removed(_)) => RecordKind::CommandRemoved,
        Payload::Queue(QueuePayload::Dispatched(_)) => RecordKind::CommandDispatched,
        Payload::Queue(QueuePayload::Cancelled(_)) => RecordKind::CommandCancelled,
        Payload::Queue(QueuePayload::InputSaved(_)) => RecordKind::InputSaved,
        Payload::Queue(QueuePayload::FollowUpsSaved(_)) => RecordKind::FollowUpsSaved,
        Payload::Tasks(TasksPayload::Saved(_)) => RecordKind::TasksSaved,
        Payload::Tasks(TasksPayload::Interrupted(_)) => RecordKind::TaskInterrupted,
        Payload::Workflow(WorkflowPayload::Opened(_)) => RecordKind::WorkflowOpened,
        Payload::Workflow(WorkflowPayload::Advanced(_)) => RecordKind::WorkflowAdvanced,
        Payload::Workflow(WorkflowPayload::Closed(_)) => RecordKind::WorkflowClosed,
        Payload::Goal(GoalPayload::Changed(_)) => RecordKind::GoalChanged,
        Payload::Team(TeamPayload::Saved(_)) => RecordKind::TeamSaved,
        Payload::Context(ContextPayload::ContinuationUsed(_)) => RecordKind::ContinuationUsed,
        Payload::Context(ContextPayload::CompactionInstalled(_)) => RecordKind::CompactionInstalled,
        Payload::Context(ContextPayload::CompactionCleared(_)) => RecordKind::CompactionCleared,
        Payload::Context(ContextPayload::SettingsSaved(_)) => RecordKind::SettingsSaved,
        Payload::Dialogue(DialoguePayload::UserMessage(_)) => RecordKind::UserMessage,
        Payload::Dialogue(DialoguePayload::SteeringAdmitted(_)) => RecordKind::SteeringAdmitted,
        Payload::Dialogue(DialoguePayload::ReplyEdited(_)) => RecordKind::ReplyEdited,
        Payload::Dialogue(DialoguePayload::QuestionAsked(_)) => RecordKind::QuestionAsked,
        Payload::Dialogue(DialoguePayload::QuestionAnswered(_)) => RecordKind::QuestionAnswered,
        Payload::Dialogue(DialoguePayload::QuestionDismissed) => RecordKind::QuestionDismissed,
        Payload::Turn(TurnPayload::Started(_)) => RecordKind::TurnStarted,
        Payload::Turn(TurnPayload::Ended(_)) => RecordKind::TurnEnded,
        Payload::Model(ModelPayload::StepStarted(_)) => RecordKind::ModelStepStarted,
        Payload::Model(ModelPayload::TextDelta(_)) => RecordKind::AssistantText,
        Payload::Model(ModelPayload::ReasoningDelta(_)) => RecordKind::AssistantReasoning,
        Payload::Model(ModelPayload::StepCompleted(_)) => RecordKind::AssistantMessage,
        Payload::Tools(ToolsPayload::Call(_)) => RecordKind::ToolCall,
        Payload::Tools(ToolsPayload::Result(_)) => RecordKind::ToolResult,
        Payload::Memory(MemoryPayload::CaptureQueued(_)) => RecordKind::MemoryCaptureQueued,
        Payload::Memory(MemoryPayload::CaptureDelivered(_)) => RecordKind::MemoryCaptureDelivered,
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

pub(crate) fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_millis() as i64)
}

/// A random identity of a catalog record or a session.
pub(crate) fn random_id() -> String {
    let mut bytes = [0u8; 16];
    let _ = getrandom::fill(&mut bytes);
    format!("{:032x}", u128::from_be_bytes(bytes))
}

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
        (directory, SharedEnvironment::new(store), conversation)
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
        let tape = SessionTape::new(store.clone(), conversation.clone());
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
        let tape = SessionTape::new(store.clone(), conversation);
        let attempt = AttemptId::new("agent-1").expect("attempt");
        tape.append(
            RecordKind::EffectStarted,
            Some(&attempt),
            None,
            &Payload::Effect(EffectPayload::Started(EffectStarted {
                attempt: attempt.clone(),
                kind: agentor_protocol::ExternalActionKind::AgentTurn,
                execution: agentor_protocol::ExternalActionExecution::Background,
                executor: Some("one".into()),
                command: None,
                tool_call: None,
                question: None,
                workflow_step: None,
                publication: None,
                goal: None,
                conversation: Some("worker".into()),
            })),
        )
        .expect("effect");
        tape.append(
            RecordKind::AgentStarted,
            Some(&attempt),
            None,
            &Payload::Agents(agentor_protocol::AgentsPayload::Started(
                agentor_protocol::AgentStarted {
                    agent_id: "one".into(),
                    conversation: Some("worker".into()),
                },
            )),
        )
        .expect("agent");
        tape.append(
            RecordKind::EffectFinished,
            Some(&attempt),
            None,
            &Payload::Effect(EffectPayload::Finished(EffectFinished {
                attempt: attempt.clone(),
                status: agentor_protocol::ExternalActionStatus::Completed,
                reply: None,
                opened_question: None,
                timeout_reason: None,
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
            Payload::Effect(EffectPayload::Started(started))
                if started.kind == agentor_protocol::ExternalActionKind::AgentTurn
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
            &Payload::Turn(TurnPayload::Started(agentor_protocol::TurnStarted::new(
                AttemptId::new("turn-1").expect("attempt"),
            ))),
        )
        .expect("turn");
        let restored = tape.restore().expect("restored");
        assert_eq!(
            restored.interrupted,
            Some(agentor_core::InterruptedTurn::OutcomeUnknown)
        );
    }
}
