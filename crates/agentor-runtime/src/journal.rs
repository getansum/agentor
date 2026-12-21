use std::{
    error::Error,
    io,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, MutexGuard},
};

use agentor_core::{CompactionSnapshot, Goal, GoalSnapshot, Session};
use agentor_model::Message;
use agentor_protocol::{AnswerQuestion, Question, QuestionAnswer, QuestionId};
use agentor_storage::{SessionId, SessionPayload, SessionStore, StorageError};
use agentor_workspace::WorkspaceRoot;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::tools::parse_answer;

mod dialogue;
mod external_actions;
pub use dialogue::SavedDialoguePage;
pub(crate) mod quality;
pub use external_actions::{
    ExternalAction, ExternalActionError, ExternalActionExecution, ExternalActionKind,
    ExternalActionStatus, WorkItemPublication,
};
pub(crate) use external_actions::{ExternalActionAttempt, ExternalActions};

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
pub(crate) struct SharedSessionStore(Arc<Mutex<SessionStore>>);

impl SharedSessionStore {
    pub(crate) fn new(store: SessionStore) -> Self {
        Self(Arc::new(Mutex::new(store)))
    }

    pub(crate) fn lock(&self) -> io::Result<MutexGuard<'_, SessionStore>> {
        self.0
            .lock()
            .map_err(|_| io::Error::other("session store unavailable"))
    }

    fn load(&self, id: &SessionId) -> Result<Option<SessionPayload>, Box<dyn Error>> {
        Ok(self.lock()?.load(id)?)
    }

    #[cfg(any(test, feature = "test-support"))]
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
    #[serde(skip_serializing_if = "Option::is_none")]
    question: Option<Q>,
    #[serde(skip_serializing_if = "Option::is_none")]
    last_question_id: Option<QuestionId>,
    #[serde(skip_serializing_if = "Option::is_none")]
    goal: Option<GoalSnapshot>,
    #[serde(skip_serializing_if = "Option::is_none")]
    compaction: Option<SavedCompaction>,
}

/// Copy through a visible message, excluding effects and summaries from its future.
pub(crate) fn fork_at(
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
        .filter(|(_, m)| crate::runtime::visible_message(m).is_some())
        .nth(index)
        .ok_or(StorageError::SessionUnavailable)?;
    if let Message::Assistant(reply) = last {
        reply.tool_calls.clear();
    }
    snapshot.messages.truncate(end + 1);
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
pub(crate) fn validate_fork(payload: &SessionPayload) -> Result<(), StorageError> {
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
pub(crate) fn last_question_id(payload: &SessionPayload) -> Result<QuestionId, serde_json::Error> {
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
    pub(crate) skill_activation: Option<(String, String)>,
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

// Only a database physically inside its own project has a portable binding.
// Explicit external databases still require the exact canonical workspace.
fn binding<'a>(path: &Path, root: &'a WorkspaceRoot) -> &'a Path {
    let local = root.as_path().join(crate::project_data::SESSION_PATH);
    if path == local || path.canonicalize().is_ok_and(|p| p == local) {
        Path::new(".")
    } else {
        root.as_path()
    }
}

impl Journal {
    pub(crate) fn recovery_lease(&self) -> io::Result<std::fs::File> {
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

    pub(crate) fn replace_recovery_marker(
        &self,
        expected: &SessionPayload,
        marker: Option<&crate::runtime::RecoveryMarker>,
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

    pub(crate) fn update_goal(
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
    pub(crate) fn suggest_title(&self, title: &str) {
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

    pub(crate) fn bind_team(
        &self,
        team: &crate::team::LocalTeam,
    ) -> Result<(), crate::team::LocalTeamError> {
        team.bind(
            self.path.clone(),
            binding(&self.path, &self.root)
                .as_os_str()
                .as_encoded_bytes()
                .to_vec(),
            self.id.clone(),
            self.root.clone(),
        )
    }

    pub(crate) fn id(&self) -> &SessionId {
        &self.id
    }

    /// Read and validate this workspace's saved goal without opening a live session.
    pub(crate) fn saved_goal(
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

    pub(crate) fn pending_input_store(&self) -> SharedSessionStore {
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

    pub(crate) fn tool_quality(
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
            let answer =
                parse_answer(question, input).map_err(|_| AnswerQuestionError::InvalidAnswer)?;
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
    #[cfg(any(test, feature = "test-support"))]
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
        if let Some(checkpoint) = &snapshot.question {
            checkpoint.validate_answer()?;
            session.restore_at_question(snapshot.messages, &checkpoint.tool_call_id)?;
        } else {
            session.restore_history(snapshot.messages)?;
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
    #[cfg(any(test, feature = "test-support"))]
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
    #[cfg(test)]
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

    pub(crate) fn switch_payload(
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
        let messages = match question {
            Some(checkpoint) => session.history_at_question(&checkpoint.tool_call_id)?,
            None => session.history_for_save()?,
        };
        let checkpoint_id = question.map_or(0, |checkpoint| checkpoint.question.id.0);
        let last = last_question_id.0.max(checkpoint_id);
        let bytes = serde_json::to_vec(&Snapshot {
            root: root.to_path_buf(),
            messages,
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
    pub(crate) fn update_goal(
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

pub(crate) type PreparedCapture<'a> = (&'a [u8; 32], &'a str, &'a [u8]);

pub(crate) struct CaptureOutbox<'a> {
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

    pub(crate) fn deliver(
        self,
        memory: &crate::memory::LocalMemory,
        cancellation: &agentor_model::CancellationToken,
    ) {
        let workspace = self.key(&memory.capture_scope());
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
            if cancellation.is_cancelled() || !memory.enqueue_intent(intent) {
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
    pub(crate) fn capture_outbox(&self) -> CaptureOutbox<'_> {
        CaptureOutbox {
            path: &self.path,
            id: &self.id,
            root: &self.root,
        }
    }
}

impl ExistingJournal {
    pub(crate) fn capture_outbox(&self) -> CaptureOutbox<'_> {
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
mod tests {
    use agentor_core::{GoalId, GoalRevision, GoalSpec, GoalStatus};
    use agentor_protocol::QuestionOption;
    use serde_json::{Value, json};

    use super::*;

    fn fixture() -> (tempfile::TempDir, Journal, Session) {
        let directory = tempfile::tempdir().unwrap();
        let root = WorkspaceRoot::new(directory.path()).unwrap();
        let journal =
            Journal::open(directory.path().join("sessions.sqlite3"), "test", root).unwrap();
        let session = Session::new("fixture".into(), String::new(), Vec::new());
        (directory, journal, session)
    }

    #[test]
    fn live_queue_reuses_snapshot_connection_without_sharing_session_rows()
    -> Result<(), Box<dyn Error>> {
        use crate::pending_input::{InputKind, PendingInput};

        let (_directory, journal, session) = fixture();
        let queue = PendingInput::default();
        let other_id = SessionId::new("other")?;
        {
            let mut store = journal.store.lock()?;
            store.register_session("workspace", Some(&journal.id))?;
            store.register_session("workspace", Some(&other_id))?;
        }

        queue.restore_with_store(journal.pending_input_store(), journal.id.clone())?;
        assert_eq!(Arc::strong_count(&journal.store.0), 2);
        // An independent reader must observe both committed writes, but the other
        // conversation has neither a queue entry nor a snapshot.
        queue.push(InputKind::Next, "follow up".into())?;
        assert!(journal.save_run_if_unchanged(&session, None, None)?);
        let reader = SessionStore::open(&journal.path)?;
        assert!(reader.pending_input(&journal.id)?.is_some());
        assert!(reader.load(&journal.id)?.is_some());
        assert!(reader.pending_input(&other_id)?.is_none());
        assert!(reader.load(&other_id)?.is_none());

        drop(queue);
        assert_eq!(Arc::strong_count(&journal.store.0), 1);
        Ok(())
    }

    #[test]
    fn terminal_memory_outbox_recovers_and_respects_revocation() {
        use crate::memory::{LocalMemory, MemoryScope, ScopeId};
        use agentor_model::CancellationToken;
        use std::num::NonZeroU32;

        let (directory, journal, mut session) = fixture();
        let path = journal.path.clone();
        let root = journal.root.clone();
        let db = directory.path().join("memory.sqlite3");
        let scope = MemoryScope::Project(ScopeId::new("test").unwrap());
        let token = CancellationToken::new();
        let latest = |memory: &LocalMemory| {
            memory
                .search("sqlite", NonZeroU32::MIN)
                .unwrap()
                .pop()
                .map(|entry| entry.text)
        };
        let mut expected = None;
        for (turn, text, revoke) in [
            ("a", "sqlite first", false),
            ("b", "sqlite revoked", true),
            ("c", "sqlite after reenable", false),
        ] {
            let journal = Journal::open(path.clone(), "test", root.clone()).unwrap();
            let memory = LocalMemory::open(&db, scope.clone()).unwrap();
            session
                .restore_history(
                    serde_json::from_value(json!([
                        {"role":"user", "content":format!("Project decision db: {text}")},
                        {"role":"assistant", "content":"OK", "tool_calls":[]}
                    ]))
                    .unwrap(),
                )
                .unwrap();
            // Hold the destination writer during the first terminal commit:
            // reading consent still works, but reservation and delivery do not.
            let lock = if turn == "a" {
                let connection = rusqlite::Connection::open(&db).unwrap();
                connection.execute_batch("BEGIN IMMEDIATE").unwrap();
                Some(connection)
            } else {
                None
            };
            let intent = memory
                .prepare_capture(session.history().unwrap(), turn, &token)
                .unwrap();
            let bytes = serde_json::to_vec(&intent).unwrap();
            if expected.is_some() {
                let stale = SessionPayload {
                    version: VERSION,
                    bytes: vec![],
                };
                assert!(
                    journal
                        .save_run_and_return_payload_with_last_question_id(
                            &session,
                            None,
                            Some(&stale),
                            QuestionId(0),
                            Some((&intent.scope, turn, &bytes)),
                        )
                        .unwrap()
                        .is_none()
                );
                let outbox = journal.capture_outbox();
                assert!(
                    SessionStore::pending_memory_capture(
                        outbox.path,
                        outbox.id,
                        &outbox.key(&intent.scope)
                    )
                    .unwrap()
                    .is_none()
                );
            }
            expected = journal
                .save_run_and_return_payload_with_last_question_id(
                    &session,
                    None,
                    expected.as_ref(),
                    QuestionId(0),
                    Some((&intent.scope, turn, &bytes)),
                )
                .unwrap();
            assert!(expected.is_some());
            // Simulate a crash at terminal commit: do not enqueue here.
            drop(journal);
            drop(memory);
            drop(lock);
            let reopened = Journal::open_existing(path.clone(), "test", root.clone()).unwrap();
            let memory = LocalMemory::open(&db, scope.clone()).unwrap();
            let outbox = reopened.capture_outbox();
            let key = outbox.key(&intent.scope);
            let pending =
                || SessionStore::pending_memory_capture(&path, &reopened.id, &key).unwrap();
            assert!(pending().is_some());
            let other_branch = LocalMemory::open(
                &db,
                MemoryScope::Worktree {
                    project: ScopeId::new("test").unwrap(),
                    worktree: ScopeId::new("different").unwrap(),
                },
            )
            .unwrap();
            reopened.capture_outbox().deliver(&other_branch, &token);
            assert!(pending().is_some());
            assert!(latest(&other_branch).is_none());
            let other_db =
                LocalMemory::open(directory.path().join("other-memory.sqlite3"), scope.clone())
                    .unwrap();
            reopened.capture_outbox().deliver(&other_db, &token);
            assert!(
                pending().is_some(),
                "another database must not acknowledge this intent"
            );
            assert!(latest(&other_db).is_none());
            assert_eq!(
                latest(&memory).as_deref(),
                (turn != "a").then_some("sqlite first")
            );
            let cancelled = CancellationToken::new();
            cancelled.cancel();
            reopened.capture_outbox().deliver(&memory, &cancelled);
            assert!(pending().is_some());
            if revoke {
                memory.set_automatic_enabled(false).unwrap();
                memory.set_automatic_enabled(true).unwrap();
            }
            if turn == "c" {
                // Simulate a crash after enqueue but before acknowledgement.
                let (_, bytes) = pending().unwrap();
                assert!(memory.enqueue_intent(serde_json::from_slice(&bytes).unwrap()));
                assert!(pending().is_some());
            }
            outbox.deliver(&memory, &token);
            assert!(pending().is_none());
            memory.resume_capture(&token);
            assert_eq!(
                latest(&memory).as_deref(),
                Some(if revoke { "sqlite first" } else { text })
            );
        }
    }

    #[test]
    fn corrupt_outbox_record_does_not_block_later_capture() {
        use crate::memory::LocalMemory;
        use agentor_memory::{MemoryScope, ScopeId};
        use agentor_model::CancellationToken;

        let (directory, journal, mut session) = fixture();
        let memory = LocalMemory::open(
            directory.path().join("memory.db"),
            MemoryScope::Project(ScopeId::new("test").unwrap()),
        )
        .unwrap();
        let token = CancellationToken::new();
        session
            .restore_history(
                serde_json::from_value(json!([
                    {"role":"user", "content":"Project decision db: sqlite recovered"},
                    {"role":"assistant", "content":"OK", "tool_calls":[]}
                ]))
                .unwrap(),
            )
            .unwrap();
        let intent = memory
            .prepare_capture(session.history().unwrap(), "later", &token)
            .unwrap();
        let first = journal
            .save_run_and_return_payload_with_last_question_id(
                &session,
                None,
                None,
                QuestionId(0),
                Some((&intent.scope, "bad", b"{invalid")),
            )
            .unwrap()
            .unwrap();
        let bytes = serde_json::to_vec(&intent).unwrap();
        assert!(
            journal
                .save_run_and_return_payload_with_last_question_id(
                    &session,
                    None,
                    Some(&first),
                    QuestionId(0),
                    Some((&intent.scope, "later", &bytes)),
                )
                .unwrap()
                .is_some()
        );
        let outbox = journal.capture_outbox();
        let key = outbox.key(&intent.scope);
        outbox.deliver(&memory, &token);
        memory.resume_capture(&token);
        let (seq, original) =
            SessionStore::pending_memory_capture(&journal.path, &journal.id, &key)
                .unwrap()
                .unwrap();
        assert_eq!(original, b"{invalid");
        assert!(
            SessionStore::pending_memory_capture_after(&journal.path, &journal.id, &key, seq)
                .unwrap()
                .is_none()
        );
        assert_eq!(
            memory.search("sqlite", std::num::NonZeroU32::MIN).unwrap()[0].text,
            "sqlite recovered"
        );
    }

    fn revised_goal() -> Goal {
        let mut goal = Goal::new(
            GoalId(42),
            GoalSpec {
                outcome: "Restore the conversation".into(),
                constraints: vec![],
            },
        );
        goal.replace_spec(
            goal.revision(),
            GoalSpec {
                outcome: "Restore the conversation after a crash".into(),
                constraints: vec!["Do not replay commands".into()],
            },
        )
        .unwrap();
        goal
    }

    fn question_history() -> Value {
        json!([
            {"role":"user", "content":"Inspect"},
            {"role":"assistant", "content":null, "tool_calls":[{"id":"q", "name":"question", "arguments":{}}]}
        ])
    }

    #[test]
    fn fork_rejects_a_checkpoint_even_if_its_answer_is_recorded() {
        let payload = |question| SessionPayload {
            version: VERSION,
            bytes: serde_json::to_vec(&json!({
                "root": ".", "messages": question_history(), "question": question,
            }))
            .unwrap(),
        };
        assert!(matches!(
            validate_fork(&payload(json!({"answer": {"status": "skipped"}}))),
            Err(StorageError::ForkPendingQuestion)
        ));
        assert!(validate_fork(&payload(Value::Null)).is_ok());
    }

    #[test]
    fn list_requires_an_existing_session_database() {
        let directory = tempfile::tempdir().unwrap();
        let root = WorkspaceRoot::new(directory.path()).unwrap();
        let path = directory.path().join("sessions.sqlite3");
        assert!(matches!(
            Journal::list(&path, &root),
            Err(SessionReadError::Storage(StorageError::Sqlite(_)))
        ));
        assert_eq!(directory.path().read_dir().unwrap().count(), 0);

        std::fs::File::create(&path).unwrap();
        assert!(matches!(
            Journal::list(&path, &root),
            Err(SessionReadError::Storage(StorageError::NotSessionDatabase))
        ));
        assert_eq!(path.metadata().unwrap().len(), 0);

        drop(SessionStore::open(&path).unwrap());
        assert!(Journal::list(&path, &root).unwrap().is_empty());
    }

    #[test]
    fn list_returns_sorted_ids_for_the_exact_workspace() {
        let (directory, mut journal, _) = fixture();
        let path = directory.path().join("sessions.sqlite3");
        let nested_path = directory.path().join("nested");
        std::fs::create_dir(&nested_path).unwrap();
        let nested = WorkspaceRoot::new(&nested_path).unwrap();
        for (id, root) in [
            ("я", &journal.root),
            ("a", &journal.root),
            ("A", &journal.root),
            (" sesión", &journal.root),
            ("nested", &nested),
        ] {
            let mut snapshot = json!({"root": root.as_path(), "messages": []});
            if id == "a" {
                snapshot["messages"] = question_history();
                snapshot["question"] = json!({
                    "tool_call_id": "q",
                    "question": {"id": 1, "text": "private question", "options": [], "multiple": false},
                    "answer": {"status": "answered", "text": "private answer"},
                });
            }
            let payload = SessionPayload {
                version: VERSION,
                bytes: serde_json::to_vec(&snapshot).unwrap(),
            };
            journal
                .store
                .save(&SessionId::new(id).unwrap(), &payload)
                .unwrap();
        }

        let before = std::fs::read(&path).unwrap();
        let ids = Journal::list(&path, &journal.root).unwrap();
        assert_eq!(
            ids.iter().map(SessionId::as_str).collect::<Vec<_>>(),
            [" sesión", "A", "a", "я"]
        );
        assert_eq!(
            Journal::list(&path, &nested).unwrap(),
            [SessionId::new("nested").unwrap()]
        );
        assert_eq!(std::fs::read(&path).unwrap(), before);
    }

    #[test]
    fn list_rejects_invalid_snapshots_without_returning_partial_ids_or_snapshot_contents() {
        let (directory, mut journal, session) = fixture();
        journal.save(&session).unwrap();
        let path = directory.path().join("sessions.sqlite3");
        let bytes = serde_json::to_vec(&json!({
            "root": journal.root.as_path(),
            "messages": question_history(),
            "question": {
                "tool_call_id": "wrong",
                "question": {"id": 1, "text": "private question", "options": [], "multiple": false},
                "answer": null,
            },
        }))
        .unwrap();
        journal
            .store
            .save(
                &SessionId::new("z").unwrap(),
                &SessionPayload {
                    version: VERSION,
                    bytes,
                },
            )
            .unwrap();
        let error = Journal::list(&path, &journal.root).unwrap_err();
        assert!(matches!(error, SessionReadError::InvalidSnapshot));
        assert_eq!(error.to_string(), "invalid session snapshot");
    }

    #[test]
    fn status_does_not_create_a_database_or_session() {
        let directory = tempfile::tempdir().unwrap();
        let root = WorkspaceRoot::new(directory.path()).unwrap();
        let path = directory.path().join("sessions.sqlite3");
        let id = SessionId::new("unknown").unwrap();
        assert!(matches!(
            Journal::status(&path, &id, &root),
            Err(SessionReadError::Storage(_))
        ));
        assert_eq!(directory.path().read_dir().unwrap().count(), 0);

        std::fs::File::create(&path).unwrap();
        assert!(matches!(
            Journal::status(&path, &id, &root),
            Err(SessionReadError::Storage(StorageError::NotSessionDatabase))
        ));
        assert_eq!(path.metadata().unwrap().len(), 0);

        let store = SessionStore::open(&path).unwrap();
        let status = Journal::status(&path, &id, &root).unwrap();
        assert_eq!(status, SessionStatus::Unknown);
        assert_eq!(
            serde_json::to_value(status).unwrap(),
            json!({"status":"unknown"})
        );
        assert_eq!(store.load(&id).unwrap(), None);
    }

    #[test]
    fn status_reports_completed_without_modifying_the_snapshot() {
        let (directory, mut journal, _) = fixture();
        let path = directory.path().join("sessions.sqlite3");
        let bytes = serde_json::to_vec_pretty(&json!({
            "root": journal.root.as_path(),
            "messages": [
                {"role":"user", "content":"private prompt"},
                {"role":"assistant", "content":"private response", "tool_calls":[]}
            ]
        }))
        .unwrap();
        let payload = SessionPayload {
            version: VERSION,
            bytes,
        };
        journal.store.save(&journal.id, &payload).unwrap();
        let status = Journal::status(&path, &journal.id, &journal.root).unwrap();
        assert_eq!(status, SessionStatus::Completed);
        assert_eq!(
            serde_json::to_value(status).unwrap(),
            json!({"status":"completed"})
        );
        assert_eq!(journal.store.load(&journal.id).unwrap(), Some(payload));
    }

    #[test]
    fn status_reports_only_the_question_id_for_pending_and_resumable_checkpoints() {
        let (directory, mut journal, mut session) = fixture();
        let path = directory.path().join("sessions.sqlite3");
        session
            .restore_at_question(serde_json::from_value(question_history()).unwrap(), "q")
            .unwrap();
        let question_id = QuestionId(42);
        let mut checkpoint = QuestionCheckpoint {
            tool_call_id: "q".into(),
            question: Question {
                id: question_id,
                text: "private question".into(),
                options: vec![QuestionOption {
                    id: "private option id".into(),
                    label: "private option label".into(),
                }],
                multiple: false,
            },
            assignment_attached: None,
            skill_activation: None,
            answer: None,
        };
        for (answer, expected, label) in [
            (
                None,
                SessionStatus::QuestionPending { question_id },
                "question_pending",
            ),
            (
                Some(QuestionAnswer::Text("private answer".into())),
                SessionStatus::AnswerRecorded { question_id },
                "answer_recorded",
            ),
            (
                Some(QuestionAnswer::Selected(vec!["private option id".into()])),
                SessionStatus::AnswerRecorded { question_id },
                "answer_recorded",
            ),
            (
                Some(QuestionAnswer::Skipped),
                SessionStatus::AnswerRecorded { question_id },
                "answer_recorded",
            ),
        ] {
            checkpoint.answer = answer.map(SavedAnswer::from);
            journal.save_question(&session, &checkpoint).unwrap();
            let payload = journal.store.load(&journal.id).unwrap().unwrap();
            let status = Journal::status(&path, &journal.id, &journal.root).unwrap();
            assert_eq!(status, expected);
            assert_eq!(
                serde_json::to_value(status).unwrap(),
                json!({"status": label, "question_id": 42})
            );
            assert_eq!(journal.store.load(&journal.id).unwrap(), Some(payload));
        }
    }

    #[test]
    fn run_saves_do_not_overwrite_a_competing_insert_or_replacement() {
        let (directory, first, mut first_session) = fixture();
        let second = Journal::open(
            directory.path().join("sessions.sqlite3"),
            first.id.as_str(),
            first.root.clone(),
        )
        .unwrap();
        let mut second_session = Session::new("fixture".into(), String::new(), Vec::new());

        let (checkpoint, first_expected) = first.restore_for_run(&mut first_session).unwrap();
        assert!(checkpoint.is_none());
        assert!(first_expected.is_none());
        let (_, second_expected) = second.restore_for_run(&mut second_session).unwrap();
        assert!(second_expected.is_none());
        second_session.set_goal(revised_goal());
        assert!(
            second
                .save_run_if_unchanged(&second_session, None, second_expected.as_ref())
                .unwrap()
        );
        let inserted = second.store.load(&second.id).unwrap().unwrap();
        assert!(
            !first
                .save_run_if_unchanged(&first_session, None, first_expected.as_ref())
                .unwrap()
        );
        assert_eq!(
            first.store.load(&first.id).unwrap().as_ref(),
            Some(&inserted)
        );

        let (_, first_expected) = first.restore_for_run(&mut first_session).unwrap();
        let (_, second_expected) = second.restore_for_run(&mut second_session).unwrap();
        assert_eq!(first_expected.as_ref(), Some(&inserted));
        assert_eq!(second_expected.as_ref(), Some(&inserted));
        let mut goal = revised_goal();
        goal.complete(goal.revision()).unwrap();
        second_session.set_goal(goal);
        assert!(
            second
                .save_run_if_unchanged(&second_session, None, second_expected.as_ref())
                .unwrap()
        );
        let replaced = second.store.load(&second.id).unwrap().unwrap();
        assert_ne!(replaced, inserted);
        assert!(
            !first
                .save_run_if_unchanged(&first_session, None, first_expected.as_ref())
                .unwrap()
        );
        assert_eq!(first.store.load(&first.id).unwrap(), Some(replaced));
    }

    #[test]
    fn reads_only_the_unanswered_question_in_the_bound_workspace() {
        let (directory, mut journal, mut session) = fixture();
        let path = directory.path().join("sessions.sqlite3");
        let question = Question {
            id: QuestionId(1),
            text: "Which option?".into(),
            options: vec![],
            multiple: false,
        };
        let mut checkpoint = QuestionCheckpoint {
            tool_call_id: "q".into(),
            question: question.clone(),
            assignment_attached: None,
            skill_activation: None,
            answer: None,
        };
        journal.save(&session).unwrap();
        assert!(
            Journal::open_question(&path, &journal.id, &journal.root)
                .unwrap()
                .is_none()
        );
        session
            .restore_at_question(serde_json::from_value(question_history()).unwrap(), "q")
            .unwrap();
        journal.save_question(&session, &checkpoint).unwrap();
        let before = journal.store.load(&journal.id).unwrap();
        assert_eq!(
            Journal::open_question(&path, &journal.id, &journal.root).unwrap(),
            Some(question)
        );
        let other_workspace = tempfile::tempdir().unwrap();
        let other_root = WorkspaceRoot::new(other_workspace.path()).unwrap();
        assert!(matches!(
            Journal::open_question(&path, &journal.id, &other_root),
            Err(SessionReadError::WorkspaceMismatch)
        ));
        let error = Journal::status(&path, &journal.id, &other_root).unwrap_err();
        assert!(matches!(error, SessionReadError::WorkspaceMismatch));
        assert_eq!(
            error.to_string(),
            "session belongs to a different workspace"
        );
        assert_eq!(journal.store.load(&journal.id).unwrap(), before);

        checkpoint.answer = Some(SavedAnswer::from(QuestionAnswer::Text("Keep it".into())));
        journal.save_question(&session, &checkpoint).unwrap();
        assert!(
            Journal::open_question(&path, &journal.id, &journal.root)
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn rejects_corrupt_question_snapshots_without_exposing_their_contents() {
        let (directory, mut journal, _) = fixture();
        for (tool_call_id, answer) in [
            ("wrong", Value::Null),
            ("q", json!({"status":"answered","selected":["private"]})),
        ] {
            let snapshot = json!({
                "root": journal.root.as_path(),
                "messages": question_history(),
                "question": {
                    "tool_call_id": tool_call_id,
                    "question": {"id":1,"text":"Which option?","options":[],"multiple":false},
                    "answer": answer,
                },
            });
            journal
                .store
                .save(
                    &journal.id,
                    &SessionPayload {
                        version: VERSION,
                        bytes: serde_json::to_vec(&snapshot).unwrap(),
                    },
                )
                .unwrap();
            assert!(matches!(
                Journal::open_question(
                    &directory.path().join("sessions.sqlite3"),
                    &journal.id,
                    &journal.root,
                ),
                Err(SessionReadError::InvalidSnapshot)
            ));
            assert!(matches!(
                Journal::answer_question(
                    &directory.path().join("sessions.sqlite3"),
                    &journal.id,
                    &journal.root,
                    QuestionId(1),
                    "new answer",
                ),
                Err(AnswerQuestionError::InvalidSnapshot)
            ));
            let error = Journal::status(
                &directory.path().join("sessions.sqlite3"),
                &journal.id,
                &journal.root,
            )
            .unwrap_err();
            assert!(matches!(error, SessionReadError::InvalidSnapshot));
            assert_eq!(error.to_string(), "invalid session snapshot");
        }
    }

    #[test]
    fn records_only_the_answer_in_an_existing_checkpoint() {
        let (directory, mut journal, mut session) = fixture();
        let path = directory.path().join("sessions.sqlite3");
        let mut snapshot = json!({
            "root": journal.root.as_path(),
            "messages": question_history(),
            "question": {
                "tool_call_id": "q",
                "question": {
                    "id": 1, "text": "Which option?", "multiple": true,
                    "options": [{"id":"private", "label":"First"}, {"id":"second", "label":"Second"}],
                },
                "answer": null,
            },
        });
        let original = SessionPayload {
            version: VERSION,
            bytes: serde_json::to_vec(&snapshot).unwrap(),
        };
        journal.store.save(&journal.id, &original).unwrap();
        let other_workspace = tempfile::tempdir().unwrap();
        let other_root = WorkspaceRoot::new(other_workspace.path()).unwrap();
        assert!(matches!(
            Journal::answer_question(&path, &journal.id, &other_root, QuestionId(1), "1"),
            Err(AnswerQuestionError::WorkspaceMismatch)
        ));
        assert!(matches!(
            Journal::answer_question(&path, &journal.id, &journal.root, QuestionId(2), "1"),
            Err(AnswerQuestionError::QuestionMismatch)
        ));
        let error =
            Journal::answer_question(&path, &journal.id, &journal.root, QuestionId(1), "1,1")
                .unwrap_err();
        assert!(matches!(error, AnswerQuestionError::InvalidAnswer));
        assert!(!error.to_string().contains("private"));
        assert_eq!(journal.store.load(&journal.id).unwrap(), Some(original));

        Journal::answer_question(&path, &journal.id, &journal.root, QuestionId(1), "2, 1\r\n")
            .unwrap();
        let recorded = journal.store.load(&journal.id).unwrap().unwrap();
        assert_eq!(recorded.version, VERSION);
        snapshot["question"]["answer"] =
            json!({"status":"answered","selected":["second","private"]});
        assert_eq!(
            serde_json::from_slice::<Value>(&recorded.bytes).unwrap(),
            snapshot
        );
        let checkpoint = journal.restore(&mut session).unwrap().unwrap();
        assert_eq!(
            serde_json::to_value(checkpoint).unwrap(),
            snapshot["question"]
        );
        assert_eq!(session.next_tool().unwrap().id, "q");
        assert!(matches!(
            Journal::answer_question(&path, &journal.id, &journal.root, QuestionId(1), "retry"),
            Err(AnswerQuestionError::NoOpenQuestion)
        ));
        assert_eq!(journal.store.load(&journal.id).unwrap(), Some(recorded));
    }

    #[test]
    fn only_empty_input_records_an_explicit_skip() {
        let (directory, mut journal, mut session) = fixture();
        let path = directory.path().join("sessions.sqlite3");
        let checkpoint = QuestionCheckpoint {
            tool_call_id: "q".into(),
            question: Question {
                id: QuestionId(1),
                text: "What next?".into(),
                options: vec![],
                multiple: false,
            },
            assignment_attached: None,
            skill_activation: None,
            answer: None,
        };
        session
            .restore_at_question(serde_json::from_value(question_history()).unwrap(), "q")
            .unwrap();
        journal.save_question(&session, &checkpoint).unwrap();
        let before = journal.store.load(&journal.id).unwrap();
        for whitespace in [" ", "\t", "\r\n", " \t\r\n"] {
            assert!(matches!(
                Journal::answer_question(
                    &path,
                    &journal.id,
                    &journal.root,
                    QuestionId(1),
                    whitespace
                ),
                Err(AnswerQuestionError::InvalidAnswer)
            ));
            assert_eq!(journal.store.load(&journal.id).unwrap(), before);
        }

        Journal::answer_question(&path, &journal.id, &journal.root, QuestionId(1), "").unwrap();
        let mut restored = Session::new("fixture".into(), String::new(), Vec::new());
        let checkpoint = journal.restore(&mut restored).unwrap().unwrap();
        assert!(matches!(checkpoint.answer, Some(SavedAnswer::Skipped)));
    }

    #[test]
    fn existing_journal_can_use_the_committed_payload_for_a_second_save() {
        let (directory, mut journal, mut session) = fixture();
        session
            .restore_at_question(serde_json::from_value(question_history()).unwrap(), "q")
            .unwrap();
        let checkpoint = QuestionCheckpoint {
            tool_call_id: "q".into(),
            question: Question {
                id: QuestionId(1),
                text: "What next?".into(),
                options: vec![],
                multiple: false,
            },
            assignment_attached: None,
            skill_activation: None,
            answer: Some(SavedAnswer::Skipped),
        };
        journal.save_question(&session, &checkpoint).unwrap();
        let existing = Journal::open_existing(
            directory.path().join("sessions.sqlite3"),
            journal.id.as_str(),
            journal.root.clone(),
        )
        .unwrap();
        let mut session = Session::new("fixture".into(), String::new(), Vec::new());
        let (mut checkpoint, original) =
            existing.restore_checkpoint(&mut session).unwrap().unwrap();
        session.set_goal(revised_goal());
        let committed = existing
            .save_and_return_payload(&session, Some(&checkpoint), &original)
            .unwrap()
            .unwrap();
        assert_ne!(committed, original);
        assert_eq!(
            journal.store.load(&journal.id).unwrap(),
            Some(committed.clone())
        );

        assert!(
            !existing
                .save_if_unchanged(&session, Some(&checkpoint), &original)
                .unwrap()
        );
        assert!(
            existing
                .save_if_unchanged(&session, Some(&checkpoint), &committed)
                .unwrap()
        );

        session.abort_turn().unwrap();
        let completed = existing
            .save_and_return_payload_with_last_question_id(
                &session,
                None,
                &committed,
                QuestionId(1),
                None,
            )
            .unwrap()
            .unwrap();
        assert_eq!(last_question_id(&completed).unwrap(), QuestionId(1));

        session
            .restore_at_question(serde_json::from_value(question_history()).unwrap(), "q")
            .unwrap();
        checkpoint.question.id = QuestionId(2);
        checkpoint.answer = None;
        let next = journal
            .save_run_and_return_payload_with_last_question_id(
                &session,
                Some(&checkpoint),
                Some(&completed),
                QuestionId(2),
                None,
            )
            .unwrap()
            .unwrap();
        assert_eq!(last_question_id(&next).unwrap(), QuestionId(2));
    }

    #[test]
    fn restores_the_revised_goal_and_compaction_after_a_completed_turn() {
        let (directory, mut journal, mut session) = fixture();
        let messages = json!([
            {"role":"user", "content":"Inspect"},
            {"role":"assistant", "content":"Complete", "tool_calls":[]}
        ]);
        session
            .restore_history(serde_json::from_value(messages.clone()).unwrap())
            .unwrap();
        let mut goal = revised_goal();
        goal.complete(goal.revision()).unwrap();
        let expected = goal.snapshot();
        session.set_goal(goal);
        let summary = CompactionSnapshot {
            covered_turns: 1,
            summary: "Inspected the project.  ".into(),
        };
        session.restore_compaction(summary.clone()).unwrap();
        journal.save(&session).unwrap();

        let root = journal.root.clone();
        drop(journal);
        let journal =
            Journal::open(directory.path().join("sessions.sqlite3"), "test", root).unwrap();
        let mut restored = Session::new("fixture".into(), String::new(), Vec::new());
        assert!(journal.restore(&mut restored).unwrap().is_none());
        assert_eq!(restored.goal().unwrap().snapshot(), expected);
        assert_eq!(restored.compaction_snapshot(), Some(summary));
        assert_eq!(
            serde_json::to_value(restored.history().unwrap()).unwrap(),
            messages
        );
    }

    #[test]
    fn preserves_the_question_checkpoint_when_revising_the_goal() {
        let (directory, mut journal, mut session) = fixture();
        let messages = question_history();
        let question = json!({
            "tool_call_id":"q",
            "question":{"id":1,"text":"Which option?","options":[],"multiple":false},
            "answer":{"status":"answered","text":"Keep it"}
        });
        let original = SessionPayload {
            version: VERSION,
            bytes: serde_json::to_vec_pretty(&json!({
                "root": journal.root.as_path(), "messages": messages, "question": question,
            }))
            .unwrap(),
        };
        assert_eq!(last_question_id(&original).unwrap(), QuestionId(1));
        journal.store.save(&journal.id, &original).unwrap();
        assert!(
            Journal::open_question(
                &directory.path().join("sessions.sqlite3"),
                &journal.id,
                &journal.root,
            )
            .unwrap()
            .is_none()
        );
        let (checkpoint, payload) = journal.restore_for_run(&mut session).unwrap();
        assert_eq!(payload.as_ref(), Some(&original));
        let checkpoint = checkpoint.unwrap();
        assert!(session.goal().is_none());
        assert_eq!(session.next_tool().unwrap().id, "q");
        let goal = revised_goal();
        let expected = goal.snapshot();
        session.set_goal(goal);
        assert!(
            journal
                .save_run_if_unchanged(&session, Some(&checkpoint), payload.as_ref())
                .unwrap()
        );

        let mut restored = Session::new("fixture".into(), String::new(), Vec::new());
        let checkpoint = journal.restore(&mut restored).unwrap().unwrap();
        assert_eq!(restored.goal().unwrap().snapshot(), expected);
        assert_eq!(serde_json::to_value(checkpoint).unwrap(), question);
        assert_eq!(
            serde_json::to_value(restored.history_at_question("q").unwrap()).unwrap(),
            messages
        );
    }

    #[test]
    fn invalid_goal_leaves_session_history_and_goal_unchanged() {
        let (directory, mut journal, mut session) = fixture();
        let previous = revised_goal();
        let expected = previous.snapshot();
        session.set_goal(previous);
        let mut invalid = expected.clone();
        invalid.status = GoalStatus::Cancelled;
        invalid.revision = GoalRevision(1);
        let snapshot = Snapshot {
            root: journal.root.as_path().to_path_buf(),
            messages: vec![Message::User {
                content: "Inspect".into(),
            }],
            question: None::<QuestionCheckpoint>,
            last_question_id: None,
            goal: Some(invalid),
            compaction: None,
        };
        journal
            .store
            .save(
                &journal.id,
                &SessionPayload {
                    version: VERSION,
                    bytes: serde_json::to_vec(&snapshot).unwrap(),
                },
            )
            .unwrap();

        assert!(matches!(
            Journal::status(
                &directory.path().join("sessions.sqlite3"),
                &journal.id,
                &journal.root,
            ),
            Err(SessionReadError::InvalidSnapshot)
        ));
        let error = journal.restore(&mut session).err().unwrap();
        assert!(matches!(
            error.downcast_ref::<agentor_core::GoalError>(),
            Some(agentor_core::GoalError::InvalidSnapshotRevision { .. })
        ));
        assert!(session.history().unwrap().is_empty());
        assert_eq!(session.goal().unwrap().snapshot(), expected);
    }

    #[test]
    fn checks_restored_answers_against_the_saved_options() {
        let question = Question {
            id: QuestionId(1),
            text: "Select a variant".into(),
            options: vec![QuestionOption {
                id: "valid".into(),
                label: "Valid".into(),
            }],
            multiple: false,
        };
        let mut checkpoint = QuestionCheckpoint {
            tool_call_id: "call-1".into(),
            assignment_attached: None,
            skill_activation: None,
            question,
            answer: Some(
                serde_json::from_value(json!({"status":"answered","selected":["invalid"]}))
                    .unwrap(),
            ),
        };
        assert!(checkpoint.validate_answer().is_err());
        checkpoint.answer = Some(
            serde_json::from_value(json!({"status":"answered","selected":["valid"]})).unwrap(),
        );
        assert!(checkpoint.validate_answer().is_ok());
    }
}
