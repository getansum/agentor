use agentor_context::HistoryGroup;
use agentor_model::{Continuation, Message};

use super::{History, Session, SessionError, aligned, compaction::CompactionState};

impl Session {
    /// History at a question boundary, including results already submitted from this batch.
    pub fn history_at_question(&self, tool_call_id: &str) -> Result<&[Message], SessionError> {
        Ok(self
            .history_at_question_with_continuations(tool_call_id)?
            .messages)
    }

    /// [`Self::history_at_question`] with the provider state aligned with it.
    pub fn history_at_question_with_continuations(
        &self,
        tool_call_id: &str,
    ) -> Result<History<'_>, SessionError> {
        if self.abort_boundary.is_none()
            || !self
                .next_tool()
                .is_some_and(|call| call.name == "question" && call.id == tool_call_id)
        {
            return Err(SessionError::InvalidQuestionCheckpoint);
        }
        Ok(History {
            messages: &self.request.messages,
            continuations: &self.continuations,
        })
    }

    /// Restores conversation state at a question. Does not run tools or contact a model.
    /// The caller must handle the question and decide how to treat later calls in the batch.
    /// A successful restore clears the installed summary and invalidates compaction candidates.
    /// Use [`Self::restore_compaction`] afterward to reinstall an associated summary.
    pub fn restore_at_question(
        &mut self,
        messages: Vec<Message>,
        tool_call_id: &str,
    ) -> Result<(), SessionError> {
        self.restore_at_question_with(messages, Vec::new(), tool_call_id)
    }

    /// Like [`Self::restore_at_question`], with the provider state that was journaled
    /// with the history. See [`Self::restore_history_with`] for how it is read.
    pub fn restore_at_question_with(
        &mut self,
        messages: Vec<Message>,
        continuations: Vec<Option<Continuation>>,
        tool_call_id: &str,
    ) -> Result<(), SessionError> {
        if self.abort_boundary.is_some() {
            return Err(SessionError::TurnActive);
        }
        let assistant_index = messages
            .iter()
            .rposition(|message| !matches!(message, Message::Tool(_)))
            .ok_or(SessionError::InvalidQuestionCheckpoint)?;
        let (prefix, batch) = messages.split_at(assistant_index);
        let Some((Message::Assistant(assistant), results)) = batch.split_first() else {
            return Err(SessionError::InvalidQuestionCheckpoint);
        };
        if !matches!(
            prefix.first(),
            Some(Message::User { .. } | Message::UserMedia { .. })
        ) {
            return Err(SessionError::InvalidQuestionCheckpoint);
        }
        HistoryGroup::new(prefix, 0)?;
        let mut ids = std::collections::HashSet::new();
        if assistant
            .tool_calls
            .iter()
            .any(|call| call.id.trim().is_empty() || !ids.insert(&call.id))
        {
            return Err(SessionError::InvalidQuestionCheckpoint);
        }
        for (result, call) in results.iter().zip(&assistant.tool_calls) {
            if !matches!(result, Message::Tool(result) if result.tool_call_id == call.id) {
                return Err(SessionError::InvalidQuestionCheckpoint);
            }
        }
        let pending = assistant.tool_calls.get(results.len()..)
            .filter(|calls| matches!(calls.first(), Some(call) if call.name == "question" && call.id == tool_call_id))
            .ok_or(SessionError::InvalidQuestionCheckpoint)?;
        // A bare user message preceding the first batch is still part of the interrupted turn.
        let boundary = if matches!(
            prefix.last(),
            Some(Message::User { .. } | Message::UserMedia { .. })
        ) {
            prefix.len() - 1
        } else {
            prefix.len()
        };
        let continuations = aligned(&messages, continuations);
        self.pending = pending.iter().cloned().collect();
        self.request.messages = messages;
        self.continuations = continuations;
        self.abort_boundary = Some(boundary);
        self.compaction = CompactionState::default();
        Ok(())
    }
}
