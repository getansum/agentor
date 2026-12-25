//! Inspect and answer persisted sessions without constructing a provider or opening a live turn.
pub use crate::quality::ToolQuality;
pub use crate::{
    ExternalAction, ExternalActionExecution, ExternalActionKind, ExternalActionStatus, Recovery,
    WorkItemPublication,
};
use agentor_core::GoalSnapshot;
use agentor_protocol::{
    AnswerQuestion, DialoguePayload, Payload, Question, QuestionAnswer, QuestionAnswered,
    QuestionId, RecordKind,
};
use agentor_storage::{EnvironmentError, EnvironmentRoot, Seq, SessionId};
use agentor_workspace::WorkspaceRoot;
use serde::Serialize;
use std::path::Path;

use crate::{ExternalActionError, ExternalActions, SessionTape, TapeError, tape::TapeEntry};

/// The saved state of a session, without any contents other than the question ID.
#[derive(Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum SessionStatus {
    /// No such session, or it holds no dialogue yet.
    Unknown,
    Completed,
    /// The latest turn has no recorded end: it is still running in another
    /// client or was interrupted.
    Unfinished,
    QuestionPending {
        question_id: QuestionId,
    },
    /// The saved question has an answer or an explicit skip and can be resumed.
    AnswerRecorded {
        question_id: QuestionId,
    },
}

/// A saved session could not be read.
#[derive(Debug, thiserror::Error)]
pub enum SessionReadError {
    #[error("the conversation tape could not be read")]
    Tape(#[from] TapeError),
    #[error(transparent)]
    Actions(#[from] ExternalActionError),
    #[error("session belongs to a different workspace")]
    WorkspaceMismatch,
    #[error("saved session no longer exists")]
    UnknownSession,
}

/// An answer could not be recorded. Diagnostics omit the input and the dialogue.
#[derive(Debug, thiserror::Error)]
pub enum AnswerQuestionError {
    #[error("the conversation tape could not be read or updated")]
    Storage,
    #[error("session has no unanswered question")]
    NoOpenQuestion,
    #[error("answer is for a different question")]
    QuestionMismatch,
    #[error("invalid answer for the open question")]
    InvalidAnswer,
    /// Another client is working in this session.
    #[error("session is in use by another client")]
    Conflict,
}

/// The saved sessions of one working root. A session of the same name in
/// another root is another session. Nothing is created: without an
/// environment every session is unknown.
pub struct SavedSessions {
    root: WorkspaceRoot,
    environment: EnvironmentRoot,
}

impl SavedSessions {
    pub fn new(
        directory: &Path,
        environment: EnvironmentRoot,
    ) -> Result<Self, agentor_workspace::WorkspaceRootError> {
        Ok(Self {
            root: WorkspaceRoot::new(directory)?,
            environment,
        })
    }

    /// The names of the sessions with a dialogue, in lexical order.
    pub fn list(&self) -> Result<Vec<SessionId>, SessionReadError> {
        let mut ids = SessionTape::sessions_of(&self.environment, &self.root)?;
        ids.sort_unstable_by(|left, right| left.as_str().cmp(right.as_str()));
        Ok(ids)
    }

    /// Aggregate retained tool messages without returning arguments, outputs or user content.
    pub fn tool_quality(&self, id: &SessionId) -> Result<Option<ToolQuality>, SessionReadError> {
        Ok(self
            .tape(id)?
            .map(|tape| crate::quality::of_tape(&tape))
            .transpose()?)
    }

    pub fn status(&self, id: &SessionId) -> Result<SessionStatus, SessionReadError> {
        let Some(tape) = self.tape(id)?.filter(SessionTape::has_dialogue) else {
            return Ok(SessionStatus::Unknown);
        };
        let restored = tape.restore()?;
        Ok(match restored.question {
            Some(saved) => {
                let question_id = saved.asked.question.id;
                if saved.answer.is_some() {
                    SessionStatus::AnswerRecorded { question_id }
                } else {
                    SessionStatus::QuestionPending { question_id }
                }
            }
            None if restored.interrupted.is_some() => SessionStatus::Unfinished,
            None => SessionStatus::Completed,
        })
    }

    /// Lists recorded attempts in commit order. An unknown outcome can also
    /// be an in-flight command of another client. This does not run any command.
    pub fn external_actions(
        &self,
        id: &SessionId,
    ) -> Result<Vec<ExternalAction>, SessionReadError> {
        let Some(tape) = self.tape(id)? else {
            return Ok(Vec::new());
        };
        Ok(ExternalActions::new(tape).actions()?)
    }

    /// The saved goal, without opening a live session.
    pub fn goal(&self, id: &SessionId) -> Result<Option<GoalSnapshot>, SessionReadError> {
        Ok(self
            .tape(id)?
            .map(|tape| tape.goal())
            .transpose()?
            .flatten())
    }

    pub fn question(&self, id: &SessionId) -> Result<Option<Question>, SessionReadError> {
        let Some(tape) = self.tape(id)? else {
            return Ok(None);
        };
        Ok(tape.restore()?.open_question().cloned())
    }

    /// Records a typed answer without resuming the turn.
    pub fn answer(
        &self,
        id: &SessionId,
        response: AnswerQuestion,
    ) -> Result<(), AnswerQuestionError> {
        self.answer_with(id, response.question_id, |question| {
            question
                .validate_answer(&response)
                .map_err(|_| AnswerQuestionError::InvalidAnswer)?;
            Ok(response.answer)
        })
    }

    /// Records an answer given as text. Only an empty `input` skips the question.
    pub fn answer_text(
        &self,
        id: &SessionId,
        question: QuestionId,
        input: &str,
    ) -> Result<(), AnswerQuestionError> {
        self.answer_with(id, question, |question| {
            let answer = agentor_protocol::parse_answer(question, input)
                .map_err(|_| AnswerQuestionError::InvalidAnswer)?;
            if answer == QuestionAnswer::Skipped && !input.is_empty() {
                return Err(AnswerQuestionError::InvalidAnswer);
            }
            Ok(answer)
        })
    }

    /// The conversation is owned while the question is checked and answered:
    /// a live client cannot continue it in between, and one that is working
    /// in it now is a conflict.
    fn answer_with(
        &self,
        id: &SessionId,
        question_id: QuestionId,
        answer: impl FnOnce(&Question) -> Result<QuestionAnswer, AnswerQuestionError>,
    ) -> Result<(), AnswerQuestionError> {
        let storage = |_| AnswerQuestionError::Storage;
        let tape = self
            .tape(id)
            .map_err(|_| AnswerQuestionError::Storage)?
            .ok_or(AnswerQuestionError::NoOpenQuestion)?;
        let _owner = tape.acquire().map_err(|error| match error {
            TapeError::Storage(EnvironmentError::ConversationBusy { .. }) => {
                AnswerQuestionError::Conflict
            }
            _ => AnswerQuestionError::Storage,
        })?;
        let restored = tape.restore().map_err(storage)?;
        let question = restored
            .open_question()
            .ok_or(AnswerQuestionError::NoOpenQuestion)?;
        if question.id != question_id {
            return Err(AnswerQuestionError::QuestionMismatch);
        }
        let answered = Payload::Dialogue(DialoguePayload::QuestionAnswered(QuestionAnswered {
            answer: answer(question)?,
        }));
        TapeEntry::record(RecordKind::QuestionAnswered, None, None, &answered)
            .and_then(|entry| tape.commit(&[entry]))
            .map_err(storage)?;
        Ok(())
    }

    /// The tape of a saved session of this workspace. `None` when the
    /// environment does not know it.
    fn tape(&self, id: &SessionId) -> Result<Option<SessionTape>, SessionReadError> {
        Ok(SessionTape::of_session(&self.environment, id, &self.root)?)
    }
}

impl SessionTape {
    /// Whether the conversation holds any message: a session is registered
    /// before its first turn.
    fn has_dialogue(&self) -> bool {
        self.records_of(Seq(0), &[RecordKind::UserMessage, RecordKind::TurnStarted])
            .is_ok_and(|records| !records.is_empty())
    }

    /// The sessions of `root` that hold a dialogue.
    fn sessions_of(
        environment: &EnvironmentRoot,
        root: &WorkspaceRoot,
    ) -> Result<Vec<SessionId>, TapeError> {
        let store = crate::SharedEnvironment::new(environment.open()?);
        let conversations = {
            let catalog = store.lock().map_err(|_| crate::tape::poisoned())?;
            let Some(binding) = catalog.workspace_by_path(root.as_path())? else {
                return Ok(Vec::new());
            };
            catalog.conversations(agentor_storage::ConversationFilter::Workspace(
                &binding.workspace,
            ))?
        };
        Ok(conversations
            .into_iter()
            .filter(|record| Self::new(store.clone(), record.id.clone()).has_dialogue())
            .filter_map(|record| SessionId::new(record.session?).ok())
            .collect())
    }
}
