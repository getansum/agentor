//! Inspect and answer persisted sessions without constructing a provider or opening a live turn.
pub use crate::quality::ToolQuality;
pub use crate::{
    AnswerQuestionError, ExternalAction, ExternalActionExecution, ExternalActionKind,
    ExternalActionStatus, SessionReadError, SessionStatus, WorkItemPublication,
};
use agentor_storage::SessionId;
use agentor_workspace::WorkspaceRoot;

use crate::Journal;
use agentor_protocol::{AnswerQuestion, Question, QuestionId};
use std::path::{Path, PathBuf};

/// All operations check the stored workspace before exposing session contents.
pub struct SavedSessions {
    database: PathBuf,
    root: WorkspaceRoot,
}

impl SavedSessions {
    pub fn new(
        directory: &Path,
        database: PathBuf,
    ) -> Result<Self, agentor_workspace::WorkspaceRootError> {
        Ok(Self {
            database,
            root: WorkspaceRoot::new(directory)?,
        })
    }

    pub fn list(&self) -> Result<Vec<SessionId>, SessionReadError> {
        Journal::list(&self.database, &self.root)
    }

    /// Aggregate retained tool messages without returning arguments, outputs or user content.
    pub fn tool_quality(&self, id: &SessionId) -> Result<Option<ToolQuality>, SessionReadError> {
        Journal::tool_quality(&self.database, id, &self.root)
    }

    pub fn status(&self, id: &SessionId) -> Result<SessionStatus, SessionReadError> {
        Journal::status(&self.database, id, &self.root)
    }

    /// Lists recorded attempts in commit order. An unknown outcome can also
    /// be an in-flight command of another client. This does not run any command.
    pub fn external_actions(
        &self,
        id: &SessionId,
    ) -> Result<Vec<ExternalAction>, SessionReadError> {
        Journal::external_actions(&self.database, id, &self.root)
    }

    pub fn question(&self, id: &SessionId) -> Result<Option<Question>, SessionReadError> {
        Journal::open_question(&self.database, id, &self.root)
    }

    pub fn answer(
        &self,
        id: &SessionId,
        response: AnswerQuestion,
    ) -> Result<(), AnswerQuestionError> {
        Journal::record_answer(&self.database, id, &self.root, response)
    }

    pub fn answer_text(
        &self,
        id: &SessionId,
        question: QuestionId,
        input: &str,
    ) -> Result<(), AnswerQuestionError> {
        Journal::answer_question(&self.database, id, &self.root, question, input)
    }
}
