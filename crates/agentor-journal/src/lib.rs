//! Session journal, durable external actions and the saved conversation view.
//!
//! The journal owns the SQLite snapshot, question checkpoints, the intent and
//! outcome log of external actions, the memory capture outbox and the editable
//! input queue that shares the same connection. It never runs a model, a tool
//! or a process.

use std::{
    error::Error,
    io,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, MutexGuard},
};

use agentor_core::{CompactionSnapshot, Goal, GoalSnapshot, Session};
use agentor_model::{Continuation, Message};
use agentor_protocol::{AnswerQuestion, Question, QuestionAnswer, QuestionId};
use agentor_storage::{SessionId, SessionPayload, SessionStore, StorageError};
use agentor_workspace::WorkspaceRoot;
use serde::{Deserialize, Serialize};
use serde_json::Value;

mod dialogue;
mod external_actions;
pub use dialogue::SavedDialoguePage;
mod pending_input;
pub mod project_local;
pub mod quality;
pub mod saved_sessions;
pub use agentor_protocol::{
    ExternalActionExecution, ExternalActionKind, ExternalActionStatus, WorkItemPublication,
};
pub use external_actions::{
    ExternalAction, ExternalActionAttempt, ExternalActionError, ExternalActions, Intent,
};
pub use pending_input::{InputKind, PendingInput, PendingMessage};

const VERSION: u32 = 1;
const SESSION_LIST_LIMIT: u32 = 1_000;

/// Persists completed turns and interactive question checkpoints with the current goal.
pub struct Journal {
    path: PathBuf,
    store: SharedSessionStore,
    id: SessionId,
    root: WorkspaceRoot,
}

/// The live snapshot journal and its editable input queue share one connection.
#[derive(Clone)]
pub struct SharedSessionStore(Arc<Mutex<SessionStore>>);

impl SharedSessionStore {
    pub fn new(store: SessionStore) -> Self {
        Self(Arc::new(Mutex::new(store)))
    }

    pub fn lock(&self) -> io::Result<MutexGuard<'_, SessionStore>> {
        self.0
            .lock()
            .map_err(|_| io::Error::other("session store unavailable"))
    }

    fn load(&self, id: &SessionId) -> Result<Option<SessionPayload>, Box<dyn Error>> {
        Ok(self.lock()?.load(id)?)
    }

    fn save(&mut self, id: &SessionId, payload: &SessionPayload) -> Result<(), Box<dyn Error>> {
        Ok(self.lock()?.save(id, payload)?)
    }
}

/// Loads and conditionally replaces a snapshot without creating a database or session.
pub struct ExistingJournal {
    path: PathBuf,
    id: SessionId,
    root: WorkspaceRoot,
}

/// The saved state of a session, without any snapshot contents other than the question ID.
#[derive(Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum SessionStatus {
    Unknown,
    Completed,
    QuestionPending {
        question_id: QuestionId,
    },
    /// The saved checkpoint has an answer or an explicit skip and can be resumed.
    AnswerRecorded {
        question_id: QuestionId,
    },
}

/// A read-only session lookup failed in storage or during snapshot validation.
#[derive(Debug, thiserror::Error)]
pub enum SessionReadError {
    #[error(transparent)]
    Storage(#[from] StorageError),
    #[error("session belongs to a different workspace")]
    WorkspaceMismatch,
    #[error("invalid session snapshot")]
    InvalidSnapshot,
    #[error("invalid external action record")]
    InvalidExternalAction,
}

/// An answer could not be recorded. Diagnostics omit input and snapshot contents.
#[derive(Debug, thiserror::Error)]
pub enum AnswerQuestionError {
    #[error("session database could not be read or updated")]
    Storage,
    #[error("session belongs to a different workspace")]
    WorkspaceMismatch,
    #[error("invalid session snapshot")]
    InvalidSnapshot,
    #[error("session has no unanswered question")]
    NoOpenQuestion,
    #[error("answer is for a different question")]
    QuestionMismatch,
    #[error("invalid answer for the open question")]
    InvalidAnswer,
    #[error("session changed while recording the answer")]
    Conflict,
}

#[derive(Debug, thiserror::Error)]
#[error("session belongs to a different workspace")]
struct WorkspaceMismatch;

#[derive(Serialize, Deserialize)]
struct Snapshot<M, Q> {
    root: PathBuf,
    messages: M,
    /// Provider-private state of the assistant messages, by position. Absent when the
    /// conversation holds none, as in every snapshot written before it existed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    continuations: Option<Vec<SavedContinuation>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    question: Option<Q>,
    #[serde(skip_serializing_if = "Option::is_none")]
    last_question_id: Option<QuestionId>,
    #[serde(skip_serializing_if = "Option::is_none")]
    goal: Option<GoalSnapshot>,
    #[serde(skip_serializing_if = "Option::is_none")]
    compaction: Option<SavedCompaction>,
}

/// Only policy-filtered observations and their original provenance are persisted
/// in the journal's memory outbox; recovery does not mine the saved conversation again.
#[derive(serde::Serialize, serde::Deserialize)]
pub struct CaptureIntent {
    pub turn: String,
    pub scope: [u8; 32],
    pub permit: [u8; 16],
    pub observed: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deferred_watermark: Option<i64>,
    pub candidates: Vec<CaptureCandidate>,
}

#[derive(serde::Serialize, serde::Deserialize)]
pub struct CaptureCandidate {
    pub id: String,
    pub text: String,
    pub user: bool,
    pub reference: String,
}

/// Desktop resumes only at a committed model-request boundary. The marker is
/// removed before dispatching a tool batch and replaced after its results commit.
#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub struct RecoveryMarker {
    pub attempt: i64,
    pub model: String,
    pub policy: String,
    pub assignment: bool,
    pub skill: Option<(String, String)>,
}

/// Client-visible projection of the saved history.
pub fn dialogue(messages: &[Message]) -> std::sync::Arc<Vec<agentor_protocol::DialogueMessage>> {
    std::sync::Arc::new(messages.iter().filter_map(visible_message).collect())
}

pub fn visible_message(message: &Message) -> Option<agentor_protocol::DialogueMessage> {
    use agentor_protocol::DialogueMessage;
    match message {
        Message::User { content } | Message::Steering { content } => {
            Some(DialogueMessage::User(content.clone()))
        }
        Message::UserMedia { content, images } => {
            Some(user_dialogue(content.clone(), images.clone()))
        }
        Message::Assistant(message) => message
            .content
            .as_ref()
            .map(|content| DialogueMessage::Agent(content.clone())),
        _ => None,
    }
}

pub fn user_dialogue(
    text: String,
    images: Vec<agentor_protocol::ImageRef>,
) -> agentor_protocol::DialogueMessage {
    if images.is_empty() {
        agentor_protocol::DialogueMessage::User(text)
    } else {
        agentor_protocol::DialogueMessage::UserMedia { text, images }
    }
}

/// Copy through a visible message, excluding effects and summaries from its future.
pub fn fork_at(
    payload: Option<SessionPayload>,
    index: usize,
) -> Result<SessionPayload, StorageError> {
    let payload = payload.ok_or(StorageError::SessionUnavailable)?;
    if payload.version != VERSION {
        return Err(StorageError::SessionUnavailable);
    }
    let mut snapshot: Snapshot<Vec<Message>, QuestionCheckpoint> =
        serde_json::from_slice(&payload.bytes).map_err(|_| StorageError::SessionUnavailable)?;
    let (end, last) = snapshot
        .messages
        .iter_mut()
        .enumerate()
        .filter(|(_, m)| visible_message(m).is_some())
        .nth(index)
        .ok_or(StorageError::SessionUnavailable)?;
    if let Message::Assistant(reply) = last {
        reply.tool_calls.clear();
    }
    snapshot.messages.truncate(end + 1);
    // Provider state of the excluded future does not follow the fork. The last
    // message lost its tool calls above, so its state no longer describes it.
    snapshot.continuations = snapshot
        .continuations
        .map(|saved| {
            saved
                .into_iter()
                .filter(|SavedContinuation { at, .. }| *at < end)
                .collect::<Vec<_>>()
        })
        .filter(|saved| !saved.is_empty());
    snapshot.question = None;
    snapshot.last_question_id = None;
    snapshot.goal = None;
    snapshot.compaction = None;
    Ok(SessionPayload {
        version: VERSION,
        bytes: serde_json::to_vec(&snapshot).map_err(|_| StorageError::SessionUnavailable)?,
    })
}

/// Forks have no source operation journal. They cannot inherit a resumable effect.
pub fn validate_fork(payload: &SessionPayload) -> Result<(), StorageError> {
    use serde::de::IgnoredAny;
    if payload.version != VERSION {
        return Err(StorageError::SessionUnavailable);
    }
    let snapshot: Snapshot<IgnoredAny, IgnoredAny> =
        serde_json::from_slice(&payload.bytes).map_err(|_| StorageError::SessionUnavailable)?;
    if snapshot.question.is_some() {
        return Err(StorageError::ForkPendingQuestion);
    }
    Ok(())
}

/// Never reuse an ID already present in the pending checkpoint.
pub fn last_question_id(payload: &SessionPayload) -> Result<QuestionId, serde_json::Error> {
    #[derive(Deserialize)]
    struct Counter {
        last_question_id: Option<QuestionId>,
        question: Option<Checkpoint>,
    }

    #[derive(Deserialize)]
    struct Checkpoint {
        question: QuestionIdentity,
    }

    #[derive(Deserialize)]
    struct QuestionIdentity {
        id: QuestionId,
    }

    let counter: Counter = serde_json::from_slice(&payload.bytes)?;
    let saved = counter.last_question_id.map_or(0, |id| id.0);
    let checkpoint = counter
        .question
        .map_or(0, |checkpoint| checkpoint.question.id.0);
    Ok(QuestionId(saved.max(checkpoint)))
}

#[derive(Serialize, Deserialize)]
struct SavedCompaction {
    covered_turns: usize,
    summary: String,
}

/// The provider state of the message at `at` in the saved history.
#[derive(Serialize, Deserialize)]
struct SavedContinuation {
    at: usize,
    continuation: Continuation,
}

/// Provider state of the messages to journal, by position. Only a message the
/// provider wrote can carry any, and an empty set is not stored.
fn saved_continuations(
    messages: &[Message],
    continuations: &[Option<Arc<Continuation>>],
) -> Option<Vec<SavedContinuation>> {
    let saved: Vec<SavedContinuation> = messages
        .iter()
        .zip(continuations)
        .enumerate()
        .filter_map(|(at, (message, continuation))| {
            continuation
                .as_ref()
                .filter(|_| matches!(message, Message::Assistant(_)))
                .map(|continuation| SavedContinuation {
                    at,
                    continuation: (**continuation).clone(),
                })
        })
        .collect();
    (!saved.is_empty()).then_some(saved)
}

/// Puts saved provider state back at the positions of the messages it was produced with.
fn aligned_continuations(
    messages: &[Message],
    saved: Option<Vec<SavedContinuation>>,
) -> io::Result<Vec<Option<Continuation>>> {
    let mut aligned = vec![None; messages.len()];
    for SavedContinuation { at, continuation } in saved.unwrap_or_default() {
        if !matches!(messages.get(at), Some(Message::Assistant(_))) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "provider state does not belong to an assistant message",
            ));
        }
        aligned[at] = Some(continuation);
    }
    Ok(aligned)
}

/// A turn paused at a question, with its tool call and any accepted answer.
#[derive(Serialize, Deserialize)]
pub struct QuestionCheckpoint {
    pub tool_call_id: String,
    pub question: Question,
    pub answer: Option<SavedAnswer>,
    /// None denotes a checkpoint saved before attachment was recorded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub assignment_attached: Option<bool>,
    /// Exact skill identity and expanded instructions selected explicitly by the user.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skill_activation: Option<(String, String)>,
}

/// Checkpoints store answers in the same format sent to the model.
#[derive(Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case", deny_unknown_fields)]
pub enum SavedAnswer {
    Answered(AnswerValue),
    Skipped,
}

/// The text or selected option IDs in an accepted answer.
#[derive(Serialize, Deserialize)]
#[serde(untagged, deny_unknown_fields)]
pub enum AnswerValue {
    Text { text: String },
    Selected { selected: Vec<String> },
}

impl From<QuestionAnswer> for SavedAnswer {
    fn from(answer: QuestionAnswer) -> Self {
        match answer {
            QuestionAnswer::Text(text) => Self::Answered(AnswerValue::Text { text }),
            QuestionAnswer::Selected(selected) => {
                Self::Answered(AnswerValue::Selected { selected })
            }
            QuestionAnswer::Skipped => Self::Skipped,
        }
    }
}

impl QuestionCheckpoint {
    fn validate_answer(&self) -> Result<(), agentor_protocol::InvalidAnswer> {
        let Some(answer) = &self.answer else {
            return Ok(());
        };
        let answer = match answer {
            SavedAnswer::Answered(AnswerValue::Text { text }) => QuestionAnswer::Text(text.clone()),
            SavedAnswer::Answered(AnswerValue::Selected { selected }) => {
                QuestionAnswer::Selected(selected.clone())
            }
            SavedAnswer::Skipped => QuestionAnswer::Skipped,
        };
        self.question.validate_answer(&AnswerQuestion {
            question_id: self.question.id,
            answer,
        })
    }
}

/// Where the project keeps its session database, relative to the workspace root.
pub const SESSION_PATH: &str = ".agentor/local/sessions.sqlite3";

// Only a database physically inside its own project has a portable binding.
// Explicit external databases still require the exact canonical workspace.
pub fn workspace_binding<'a>(path: &Path, root: &'a WorkspaceRoot) -> &'a Path {
    let local = root.as_path().join(SESSION_PATH);
    if path == local || path.canonicalize().is_ok_and(|p| p == local) {
        Path::new(".")
    } else {
        root.as_path()
    }
}

use workspace_binding as binding;

impl Journal {
    pub fn recovery_lease(&self) -> io::Result<std::fs::File> {
        // Keep the inode stable so simultaneous opens cannot acquire different locks.
        let key = blake3::hash(self.id.as_str().as_bytes());
        let mut path = self.path.canonicalize()?.into_os_string();
        path.push(format!(".{key}.desktop-recovery.lock"));
        let file = std::fs::File::options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)?;
        file.try_lock().map_err(io::Error::from)?;
        Ok(file)
    }

    pub fn replace_recovery_marker(
        &self,
        expected: &SessionPayload,
        marker: Option<&RecoveryMarker>,
    ) -> Result<Option<SessionPayload>, Box<dyn Error>> {
        let mut fields: serde_json::Map<String, serde_json::Value> =
            serde_json::from_slice(&expected.bytes)?;
        if let Some(marker) = marker {
            fields.insert("desktop_recovery".into(), serde_json::to_value(marker)?);
        } else {
            fields.remove("desktop_recovery");
        }
        let replacement = SessionPayload {
            version: expected.version,
            bytes: serde_json::to_vec(&fields)?,
        };
        Ok(self
            .store
            .lock()?
            .compare_and_swap(&self.id, Some(expected), &replacement)?
            .then_some(replacement))
    }

    pub fn update_goal(
        &self,
        expected: &SessionPayload,
        goal: &GoalSnapshot,
    ) -> Result<Option<SessionPayload>, Box<dyn Error>> {
        let replacement = with_goal(expected, goal)?;
        Ok(self
            .store
            .lock()?
            .compare_and_swap(&self.id, Some(expected), &replacement)?
            .then_some(replacement))
    }

    /// Display metadata is best effort: a failed suggestion must not undo a committed goal.
    pub fn suggest_title(&self, title: &str) {
        let title = title.split_whitespace().collect::<Vec<_>>().join(" ");
        let mut chars = title.chars().filter(|c| {
            !c.is_control() && !matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
        });
        let mut short: String = chars.by_ref().take(72).collect();
        if chars.next().is_some() {
            short.pop();
            short.push('…');
        }
        if short.trim().is_empty() {
            return;
        }
        let result = self.store.lock().and_then(|store| {
            store
                .suggest_title(&self.id, short.trim())
                .map_err(io::Error::other)
        });
        if let Err(error) = result {
            agentor_diagnostics::warn!(event = "session_title_failed", %error);
        }
    }

    pub fn id(&self) -> &SessionId {
        &self.id
    }

    /// Database file backing this journal.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Workspace the session is bound to.
    pub fn root(&self) -> &WorkspaceRoot {
        &self.root
    }

    /// Binding stored with project-local records; see [`workspace_binding`].
    pub fn workspace_binding(&self) -> &Path {
        workspace_binding(&self.path, &self.root)
    }

    /// Read and validate this workspace's saved goal without opening a live session.
    pub fn saved_goal(
        path: &Path,
        id: &SessionId,
        root: &WorkspaceRoot,
    ) -> Result<Option<GoalSnapshot>, SessionReadError> {
        let Some(payload) = SessionStore::load_existing(path, id)? else {
            return Ok(None);
        };
        let (session, _) = Self::restore_for_inspection(&payload, binding(path, root))?;
        Ok(session.goal().map(Goal::snapshot))
    }

    /// Opens or creates the database and binds a session ID to this workspace.
    pub fn open(path: PathBuf, id: &str, root: WorkspaceRoot) -> Result<Self, Box<dyn Error>> {
        let id = SessionId::new(id)?;
        agentor_diagnostics::info!(event = "session_journal_opening", session_id = id.as_str(), database = %path.display());
        let store = SharedSessionStore::new(SessionStore::open(&path)?);
        Ok(Self {
            store,
            id,
            root,
            path,
        })
    }

    pub fn pending_input_store(&self) -> SharedSessionStore {
        self.store.clone()
    }

    /// Binds an existing-only journal. The database is opened on the first restore.
    pub fn open_existing(
        path: PathBuf,
        id: &str,
        root: WorkspaceRoot,
    ) -> Result<ExistingJournal, Box<dyn Error>> {
        Ok(ExistingJournal {
            path,
            id: SessionId::new(id)?,
            root,
        })
    }

    pub fn tool_quality(
        path: &Path,
        id: &SessionId,
        root: &WorkspaceRoot,
    ) -> Result<Option<quality::ToolQuality>, SessionReadError> {
        let Some(payload) = SessionStore::load_existing(path, id)? else {
            return Ok(None);
        };
        let (session, checkpoint) = Self::restore_for_inspection(&payload, binding(path, root))?;
        let history = match checkpoint {
            Some(question) => session.history_at_question(&question.tool_call_id),
            None => session.history_for_save(),
        }
        .map_err(|_| SessionReadError::InvalidSnapshot)?;
        let actions = Self::external_actions(path, id, root)?;
        Ok(Some(quality::summarize(history, &actions)))
    }

    /// Reads the saved state of a session without creating the database or a row.
    /// `Unknown` means the database exists but contains no snapshot for this ID.
    pub fn status(
        path: &Path,
        id: &SessionId,
        root: &WorkspaceRoot,
    ) -> Result<SessionStatus, SessionReadError> {
        let Some(payload) = SessionStore::load_existing(path, id)? else {
            return Ok(SessionStatus::Unknown);
        };
        let Some(checkpoint) = Self::validated_checkpoint(&payload, binding(path, root))? else {
            return Ok(SessionStatus::Completed);
        };
        let question_id = checkpoint.question.id;
        if checkpoint.answer.is_some() {
            Ok(SessionStatus::AnswerRecorded { question_id })
        } else {
            Ok(SessionStatus::QuestionPending { question_id })
        }
    }

    /// Lists IDs from an existing session database in case-sensitive UTF-8 lexical order.
    /// Uses the regular restore validation and skips snapshots it identifies as belonging to
    /// another workspace. Any other validation failure aborts the list without returning IDs.
    /// The database may contain up to 1,000 rows across all workspaces; beyond that this
    /// returns `StorageError::SessionScanLimitExceeded`. Individual snapshot and ID sizes
    /// have the same limits as in ordinary storage reads.
    pub fn list(path: &Path, root: &WorkspaceRoot) -> Result<Vec<SessionId>, SessionReadError> {
        let mut ids = Vec::new();
        let root = binding(path, root);
        SessionStore::visit_conversations(path, SESSION_LIST_LIMIT, |id, payload| {
            match Self::validated_checkpoint(payload, root) {
                Ok(_) => ids.push(id),
                Err(SessionReadError::WorkspaceMismatch) => (),
                Err(error) => return Err(error),
            }
            Ok(())
        })?;
        ids.sort_unstable_by(|left, right| left.as_str().cmp(right.as_str()));
        Ok(ids)
    }

    /// Reads an unanswered question from an existing database for this workspace.
    /// An unknown session or a valid snapshot without an unanswered question returns `None`.
    pub fn open_question(
        path: &Path,
        id: &SessionId,
        root: &WorkspaceRoot,
    ) -> Result<Option<Question>, SessionReadError> {
        let Some(payload) = SessionStore::load_existing(path, id)? else {
            return Ok(None);
        };
        Ok(Self::validated_checkpoint(&payload, binding(path, root))?
            .filter(|checkpoint| checkpoint.answer.is_none())
            .map(|checkpoint| checkpoint.question))
    }

    /// Records an explicit answer without resuming the turn or creating storage.
    /// Only an empty `input` explicitly skips the question.
    /// Callers must serialize question lookup, answering, and other session operations for
    /// the same session ID. Older snapshots may reuse question IDs across turns.
    pub fn answer_question(
        path: &Path,
        id: &SessionId,
        root: &WorkspaceRoot,
        question_id: QuestionId,
        input: &str,
    ) -> Result<(), AnswerQuestionError> {
        Self::answer_with(path, id, root, question_id, |question| {
            let answer = agentor_protocol::parse_answer(question, input)
                .map_err(|_| AnswerQuestionError::InvalidAnswer)?;
            if answer == QuestionAnswer::Skipped && !input.is_empty() {
                return Err(AnswerQuestionError::InvalidAnswer);
            }
            Ok(answer)
        })
    }

    /// Records a typed answer for a session that is not currently open. The
    /// original snapshot is replaced only if it still matches what was read.
    pub fn record_answer(
        path: &Path,
        id: &SessionId,
        root: &WorkspaceRoot,
        response: AnswerQuestion,
    ) -> Result<(), AnswerQuestionError> {
        Self::answer_with(path, id, root, response.question_id, |question| {
            question
                .validate_answer(&response)
                .map_err(|_| AnswerQuestionError::InvalidAnswer)?;
            Ok(response.answer)
        })
    }

    fn answer_with(
        path: &Path,
        id: &SessionId,
        root: &WorkspaceRoot,
        question_id: QuestionId,
        answer: impl FnOnce(&Question) -> Result<QuestionAnswer, AnswerQuestionError>,
    ) -> Result<(), AnswerQuestionError> {
        let payload = SessionStore::load_existing(path, id)
            .map_err(|_| AnswerQuestionError::Storage)?
            .ok_or(AnswerQuestionError::NoOpenQuestion)?;
        let checkpoint = Self::validated_checkpoint(&payload, binding(path, root))
            .map_err(|error| match error {
                SessionReadError::Storage(_) => AnswerQuestionError::Storage,
                SessionReadError::WorkspaceMismatch => AnswerQuestionError::WorkspaceMismatch,
                SessionReadError::InvalidSnapshot | SessionReadError::InvalidExternalAction => {
                    AnswerQuestionError::InvalidSnapshot
                }
            })?
            .filter(|checkpoint| checkpoint.answer.is_none())
            .ok_or(AnswerQuestionError::NoOpenQuestion)?;
        if checkpoint.question.id != question_id {
            return Err(AnswerQuestionError::QuestionMismatch);
        }
        let answer = answer(&checkpoint.question)?;

        // Change only the answer field of the validated snapshot, preserving its format version.
        let mut snapshot: Value = serde_json::from_slice(&payload.bytes)
            .map_err(|_| AnswerQuestionError::InvalidSnapshot)?;
        let question = snapshot
            .get_mut("question")
            .and_then(Value::as_object_mut)
            .ok_or(AnswerQuestionError::InvalidSnapshot)?;
        question.insert(
            "answer".into(),
            serde_json::to_value(SavedAnswer::from(answer))
                .map_err(|_| AnswerQuestionError::InvalidSnapshot)?,
        );
        let replacement = SessionPayload {
            version: payload.version,
            bytes: serde_json::to_vec(&snapshot)
                .map_err(|_| AnswerQuestionError::InvalidSnapshot)?,
        };
        if !SessionStore::compare_and_swap_existing(path, id, &payload, &replacement)
            .map_err(|_| AnswerQuestionError::Storage)?
        {
            return Err(AnswerQuestionError::Conflict);
        }
        Ok(())
    }

    fn validated_checkpoint(
        payload: &SessionPayload,
        root: &Path,
    ) -> Result<Option<QuestionCheckpoint>, SessionReadError> {
        Ok(Self::restore_for_inspection(payload, root)?.1)
    }

    fn restore_for_inspection(
        payload: &SessionPayload,
        root: &Path,
    ) -> Result<(Session, Option<QuestionCheckpoint>), SessionReadError> {
        // Use the same validation as resume, without a provider or a live session.
        let mut validation_session = Session::new(String::new(), String::new(), Vec::new());
        let checkpoint =
            Self::restore_payload(payload, root, &mut validation_session).map_err(|error| {
                if error.is::<WorkspaceMismatch>() {
                    SessionReadError::WorkspaceMismatch
                } else {
                    // Decoder and validation errors can quote snapshot contents.
                    SessionReadError::InvalidSnapshot
                }
            })?;
        Ok((validation_session, checkpoint))
    }

    /// Loads history and any saved goal, returning the checkpoint if the turn needs to resume.
    /// A snapshot without a goal leaves any installed goal in place.
    pub fn restore(
        &self,
        session: &mut Session,
    ) -> Result<Option<QuestionCheckpoint>, Box<dyn Error>> {
        let (checkpoint, _) = self.restore_for_run(session)?;
        Ok(checkpoint)
    }

    /// Restores the session and returns the exact payload read, or `None` if the row was absent.
    pub fn restore_for_run(
        &self,
        session: &mut Session,
    ) -> Result<(Option<QuestionCheckpoint>, Option<SessionPayload>), Box<dyn Error>> {
        let Some(payload) = self.store.load(&self.id)? else {
            agentor_diagnostics::info!(
                event = "session_restored",
                session_id = self.id.as_str(),
                found = false
            );
            return Ok((None, None));
        };
        let checkpoint = Self::restore_payload(&payload, binding(&self.path, &self.root), session)
            .inspect_err(|_| {
                agentor_diagnostics::warn!(
                    event = "session_restore_failed",
                    session_id = self.id.as_str(),
                    version = payload.version,
                    bytes = payload.bytes.len()
                )
            })?;
        agentor_diagnostics::info!(
            event = "session_restored",
            session_id = self.id.as_str(),
            found = true,
            version = payload.version,
            bytes = payload.bytes.len(),
            pending_question = checkpoint.as_ref().map(|c| c.question.id.0)
        );
        Ok((checkpoint, Some(payload)))
    }

    fn restore_payload(
        payload: &SessionPayload,
        root: &Path,
        session: &mut Session,
    ) -> Result<Option<QuestionCheckpoint>, Box<dyn Error>> {
        if payload.version != VERSION {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "unsupported session snapshot version",
            )
            .into());
        }
        let snapshot: Snapshot<Vec<Message>, QuestionCheckpoint> =
            serde_json::from_slice(&payload.bytes)?;
        if snapshot.root != root {
            return Err(WorkspaceMismatch.into());
        }
        let goal = snapshot.goal.map(Goal::from_snapshot).transpose()?;
        let continuations = aligned_continuations(&snapshot.messages, snapshot.continuations)?;
        if let Some(checkpoint) = &snapshot.question {
            checkpoint.validate_answer()?;
            session.restore_at_question_with(
                snapshot.messages,
                continuations,
                &checkpoint.tool_call_id,
            )?;
        } else {
            session.restore_history_with(snapshot.messages, continuations)?;
        }
        if let Some(SavedCompaction {
            covered_turns,
            summary,
        }) = snapshot.compaction
        {
            session.restore_compaction(CompactionSnapshot {
                covered_turns,
                summary,
            })?;
        }
        if let Some(goal) = goal {
            session.set_goal(goal);
        }
        Ok(snapshot.question)
    }

    /// Replaces any saved snapshot with the completed session. For concurrent
    /// access, use [`Self::save_run_if_unchanged`] to detect conflicting updates.
    pub fn save(&mut self, session: &Session) -> Result<(), Box<dyn Error>> {
        let payload = Self::snapshot_payload(
            binding(&self.path, &self.root),
            session,
            None,
            QuestionId(0),
        )?;
        self.store.save(&self.id, &payload)?;
        Ok(())
    }

    /// Unconditionally saves the original question boundary and any accepted answer.
    /// For concurrent access, use [`Self::save_run_if_unchanged`].
    pub fn save_question(
        &mut self,
        session: &Session,
        checkpoint: &QuestionCheckpoint,
    ) -> Result<(), Box<dyn Error>> {
        let payload = Self::snapshot_payload(
            binding(&self.path, &self.root),
            session,
            Some(checkpoint),
            QuestionId(0),
        )?;
        self.store.save(&self.id, &payload)?;
        Ok(())
    }

    /// Saves a completed turn or question checkpoint if the row still matches the read at restore.
    /// Returns `false` on conflict, including when a row appeared after an absent read.
    #[cfg(test)]
    pub fn save_run_if_unchanged(
        &self,
        session: &Session,
        checkpoint: Option<&QuestionCheckpoint>,
        expected: Option<&SessionPayload>,
    ) -> Result<bool, Box<dyn Error>> {
        Ok(self
            .save_run_and_return_payload(session, checkpoint, expected)?
            .is_some())
    }

    /// Returns the exact committed bytes for the next conditional save.
    /// `None` means the stored state no longer matches `expected`.
    #[cfg(test)]
    pub fn save_run_and_return_payload(
        &self,
        session: &Session,
        checkpoint: Option<&QuestionCheckpoint>,
        expected: Option<&SessionPayload>,
    ) -> Result<Option<SessionPayload>, Box<dyn Error>> {
        let last = expected
            .map(last_question_id)
            .transpose()?
            .unwrap_or(QuestionId(0));
        self.save_run_and_return_payload_with_last_question_id(
            session, checkpoint, expected, last, None,
        )
    }

    /// Conditionally saves a turn or checkpoint with its question ID counter.
    /// Returns the committed payload on success, or `None` on conflict.
    pub fn save_run_and_return_payload_with_last_question_id(
        &self,
        session: &Session,
        checkpoint: Option<&QuestionCheckpoint>,
        expected: Option<&SessionPayload>,
        last_question_id: QuestionId,
        capture: Option<PreparedCapture<'_>>,
    ) -> Result<Option<SessionPayload>, Box<dyn Error>> {
        let replacement = Self::snapshot_payload(
            binding(&self.path, &self.root),
            session,
            checkpoint,
            last_question_id,
        )?;
        let key = capture.map(|(scope, _, _)| self.capture_outbox().key(scope));
        let saved = self
            .store
            .lock()?
            .compare_and_swap_with_capture(&self.id, expected, &replacement, capture.zip(key.as_ref()).map(|((_, turn, payload), key)| (key.as_slice(), turn, payload)))
            .inspect_err(|error| agentor_diagnostics::warn!(event = "session_save_failed", session_id = self.id.as_str(), error = %error))?;
        log_save(&self.id, saved, &replacement, checkpoint);
        Ok(saved.then_some(replacement))
    }

    pub fn switch_payload(
        &self,
        session: &Session,
        last: QuestionId,
    ) -> Result<SessionPayload, Box<dyn Error>> {
        Self::snapshot_payload(binding(&self.path, &self.root), session, None, last)
    }

    fn snapshot_payload(
        root: &Path,
        session: &Session,
        question: Option<&QuestionCheckpoint>,
        last_question_id: QuestionId,
    ) -> Result<SessionPayload, Box<dyn Error>> {
        let history = match question {
            Some(checkpoint) => {
                session.history_at_question_with_continuations(&checkpoint.tool_call_id)?
            }
            None => session.history_for_save_with_continuations()?,
        };
        let checkpoint_id = question.map_or(0, |checkpoint| checkpoint.question.id.0);
        let last = last_question_id.0.max(checkpoint_id);
        let bytes = serde_json::to_vec(&Snapshot {
            root: root.to_path_buf(),
            messages: history.messages,
            continuations: saved_continuations(history.messages, history.continuations),
            question,
            last_question_id: (last != 0).then_some(QuestionId(last)),
            goal: session.goal().map(Goal::snapshot),
            compaction: session.compaction_snapshot().map(
                |CompactionSnapshot {
                     covered_turns,
                     summary,
                 }| SavedCompaction {
                    covered_turns,
                    summary,
                },
            ),
        })?;
        Ok(SessionPayload {
            version: VERSION,
            bytes,
        })
    }
}

impl ExistingJournal {
    pub fn update_goal(
        &self,
        expected: &SessionPayload,
        goal: &GoalSnapshot,
    ) -> Result<Option<SessionPayload>, Box<dyn Error>> {
        let replacement = with_goal(expected, goal)?;
        Ok(
            SessionStore::compare_and_swap_existing(&self.path, &self.id, expected, &replacement)?
                .then_some(replacement),
        )
    }

    /// Returns the checkpoint and the exact stored payload to use for a conditional save.
    pub fn restore_checkpoint(
        &self,
        session: &mut Session,
    ) -> Result<Option<(QuestionCheckpoint, SessionPayload)>, Box<dyn Error>> {
        let Some(payload) = SessionStore::load_existing(&self.path, &self.id)? else {
            agentor_diagnostics::info!(
                event = "session_restored",
                session_id = self.id.as_str(),
                found = false
            );
            return Ok(None);
        };
        let checkpoint =
            Journal::restore_payload(&payload, binding(&self.path, &self.root), session)
                .inspect_err(|_| {
                    agentor_diagnostics::warn!(
                        event = "session_restore_failed",
                        session_id = self.id.as_str(),
                        version = payload.version,
                        bytes = payload.bytes.len()
                    )
                })?;
        agentor_diagnostics::info!(
            event = "session_restored",
            session_id = self.id.as_str(),
            found = true,
            version = payload.version,
            bytes = payload.bytes.len(),
            pending_question = checkpoint.as_ref().map(|c| c.question.id.0)
        );
        Ok(checkpoint.map(|checkpoint| (checkpoint, payload)))
    }

    /// Returns false if the saved snapshot was replaced or removed since restore.
    #[cfg(test)]
    pub fn save_if_unchanged(
        &self,
        session: &Session,
        checkpoint: Option<&QuestionCheckpoint>,
        expected: &SessionPayload,
    ) -> Result<bool, Box<dyn Error>> {
        Ok(self
            .save_and_return_payload(session, checkpoint, expected)?
            .is_some())
    }

    /// Returns the exact committed snapshot to use for the next conditional save.
    /// Returns `None` if the row was replaced or removed since restore.
    #[cfg(test)]
    pub fn save_and_return_payload(
        &self,
        session: &Session,
        checkpoint: Option<&QuestionCheckpoint>,
        expected: &SessionPayload,
    ) -> Result<Option<SessionPayload>, Box<dyn Error>> {
        self.save_and_return_payload_with_last_question_id(
            session,
            checkpoint,
            expected,
            last_question_id(expected)?,
            None,
        )
    }

    /// Conditionally saves a turn or checkpoint with its question ID counter.
    /// Returns the committed payload on success, or `None` on conflict.
    pub fn save_and_return_payload_with_last_question_id(
        &self,
        session: &Session,
        checkpoint: Option<&QuestionCheckpoint>,
        expected: &SessionPayload,
        last_question_id: QuestionId,
        capture: Option<PreparedCapture<'_>>,
    ) -> Result<Option<SessionPayload>, Box<dyn Error>> {
        let replacement = Journal::snapshot_payload(
            binding(&self.path, &self.root),
            session,
            checkpoint,
            last_question_id,
        )?;
        let key = capture.map(|(scope, _, _)| self.capture_outbox().key(scope));
        let saved = SessionStore::compare_and_swap_existing_with_capture(
            &self.path, &self.id, expected, &replacement,
            capture.zip(key.as_ref()).map(|((_, turn, payload), key)| (key.as_slice(), turn, payload)),
        )
                .inspect_err(|error| agentor_diagnostics::warn!(event = "session_save_failed", session_id = self.id.as_str(), error = %error))?;
        log_save(&self.id, saved, &replacement, checkpoint);
        Ok(saved.then_some(replacement))
    }
}

pub type PreparedCapture<'a> = (&'a [u8; 32], &'a str, &'a [u8]);

pub struct CaptureOutbox<'a> {
    path: &'a Path,
    id: &'a SessionId,
    root: &'a WorkspaceRoot,
}

impl CaptureOutbox<'_> {
    fn key(&self, scope: &[u8; 32]) -> [u8; 32] {
        let mut key = blake3::Hasher::new();
        key.update(scope);
        key.update(binding(self.path, self.root).as_os_str().as_encoded_bytes());
        *key.finalize().as_bytes()
    }

    /// Drains the saved capture intents for `scope`. `enqueue` returns `false`
    /// to stop; the record is acknowledged only after it is accepted.
    pub fn deliver(
        self,
        scope: [u8; 32],
        cancellation: &agentor_model::CancellationToken,
        mut enqueue: impl FnMut(CaptureIntent) -> bool,
    ) {
        let workspace = self.key(&scope);
        let mut after = 0;
        while !cancellation.is_cancelled() {
            let (seq, payload) = match SessionStore::pending_memory_capture_after(
                self.path, self.id, &workspace, after,
            ) {
                Ok(Some(record)) => record,
                Ok(None) => break,
                Err(_) => {
                    agentor_diagnostics::warn!(
                        event = "memory_capture_failed",
                        stage = "outbox_read"
                    );
                    break;
                }
            };
            after = seq;
            let Ok(intent) = serde_json::from_slice(&payload) else {
                // Keep the original for reconciliation, but allow later jobs to run.
                agentor_diagnostics::warn!(
                    event = "memory_capture_failed",
                    stage = "outbox_decode",
                    seq
                );
                continue;
            };
            if cancellation.is_cancelled() || !enqueue(intent) {
                break;
            }
            if SessionStore::acknowledge_memory_capture(self.path, self.id, &workspace, seq)
                .is_err()
            {
                agentor_diagnostics::warn!(event = "memory_capture_failed", stage = "outbox_ack");
                break;
            }
        }
    }
}

impl Journal {
    pub fn capture_outbox(&self) -> CaptureOutbox<'_> {
        CaptureOutbox {
            path: &self.path,
            id: &self.id,
            root: &self.root,
        }
    }
}

impl ExistingJournal {
    pub fn capture_outbox(&self) -> CaptureOutbox<'_> {
        CaptureOutbox {
            path: &self.path,
            id: &self.id,
            root: &self.root,
        }
    }
}

// Keep the exact saved conversation/checkpoint intact. The active tool batch
// may not yet have all its results and cannot be journalled as history.
fn with_goal(expected: &SessionPayload, goal: &GoalSnapshot) -> serde_json::Result<SessionPayload> {
    let mut snapshot: serde_json::Map<String, serde_json::Value> =
        serde_json::from_slice(&expected.bytes)?;
    snapshot.insert("goal".into(), serde_json::to_value(goal)?);
    Ok(SessionPayload {
        version: expected.version,
        bytes: serde_json::to_vec(&snapshot)?,
    })
}

fn log_save(
    id: &SessionId,
    saved: bool,
    payload: &SessionPayload,
    checkpoint: Option<&QuestionCheckpoint>,
) {
    if saved {
        agentor_diagnostics::info!(
            event = "session_saved",
            session_id = id.as_str(),
            bytes = payload.bytes.len(),
            question_id = checkpoint.map(|c| c.question.id.0),
            answer_recorded = checkpoint.is_some_and(|c| c.answer.is_some())
        );
    } else {
        agentor_diagnostics::warn!(event = "session_save_conflict", session_id = id.as_str());
    }
}

#[cfg(test)]
#[path = "lib_tests.rs"]
mod tests;
