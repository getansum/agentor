//! What a live session leaves on its tape.
//!
//! [`SessionLog`] is the only writer of the session's dialogue, goal and
//! compaction (docs/session-event-log.md). It owns the conversation while a
//! turn runs or an idle change is written, so another client can neither
//! continue the same dialogue nor lose a change to this one. Between turns the
//! conversation is free: a change made there by another client is found at the
//! next claim, before the model or a tool runs.
//!
//! A session that is not saved has a tape in memory ([`SessionTape::in_memory`]):
//! clients follow it the same way, and operations that need a saved
//! conversation are not offered.

use std::collections::BTreeMap;

use agentor_core::{
    CompactionSnapshot, Goal, GoalSnapshot, RestoredSession, Session, SessionError, TurnEvent,
};
use agentor_model::ToolResult;
use agentor_protocol::{
    AnswerQuestion, AttemptId, CommandId, ContextPayload, ImageRef, Payload, Question, QuestionId,
    ResumePoint, ToolSummary,
};
use agentor_storage::{ConversationLock, EnvironmentError, Seq};

use crate::{
    runtime::timeline::TurnRecorder,
    session_store::{
        AttemptNumber, CaptureIntent, CaptureOutbox, ExternalActionAttempt, ExternalActionError,
        ExternalActionStatus, ExternalActions, QuestionCheckpoint, SavedAnswer, SessionTape,
        TapeEntry, TapeError,
    },
};

/// The session could not be saved: its tape is what it is restored from.
#[derive(Debug, thiserror::Error)]
pub enum SaveError {
    #[error("the session is in use by another client")]
    Busy,
    #[error("the session was changed by another client; reopen it")]
    Changed,
    #[error("question ID limit reached")]
    QuestionLimit,
    #[error("could not save the session: {0}")]
    Tape(#[source] TapeError),
    #[error("could not save the session: {0}")]
    Attempt(#[from] ExternalActionError),
}

impl From<TapeError> for SaveError {
    fn from(error: TapeError) -> Self {
        match error {
            TapeError::Storage(EnvironmentError::ConversationBusy { .. }) => Self::Busy,
            error => Self::Tape(error),
        }
    }
}

impl From<SaveError> for SessionError {
    fn from(error: SaveError) -> Self {
        Self::Persistence(error.to_string())
    }
}

/// The tape does not restore into this session.
#[derive(Debug, thiserror::Error)]
pub enum RestoreError {
    #[error(transparent)]
    Tape(#[from] TapeError),
    #[error("the tape has no model step for its open question")]
    MissingQuestionStep,
    #[error("the tape holds an invalid goal: {0}")]
    Goal(String),
    #[error(transparent)]
    Session(#[from] SessionError),
}

/// A question answer that was not recorded.
#[derive(Debug, thiserror::Error)]
pub enum AnswerError {
    #[error("question already has an answer")]
    Answered,
    #[error(transparent)]
    Invalid(#[from] agentor_protocol::InvalidAnswer),
    #[error(transparent)]
    Save(#[from] SaveError),
}

pub struct SessionLog {
    tape: SessionTape,
    /// Whether the tape outlives the process.
    saved: bool,
    /// The position up to which this session knows the dialogue.
    seen: Seq,
    rewind_source: Option<i64>,
    /// Question IDs are never reused within a conversation.
    last_question: u64,
    /// The model request a turn was interrupted at, as found on the tape.
    interrupted: Option<InterruptedStep>,
    owner: Option<ConversationLock>,
    turn: Option<OpenTurn>,
}

struct OpenTurn {
    attempt: ExternalActionAttempt,
    recorder: TurnRecorder,
    /// The client continues this turn if it is interrupted at a request.
    resumable: bool,
    /// Until a reply or new prompt replaces the question, preserve its own
    /// recovery path. A model boundary would settle the saved tool batch.
    continuing_question: bool,
    /// The turn stands at a recorded model request: nothing it could repeat
    /// has happened since.
    at_request: bool,
    /// A tool of this turn was started: its effects may have happened.
    invoked_tool: bool,
    /// What clients show of results that are not in the dialogue yet.
    details: BTreeMap<String, ResultDetail>,
}

/// What a client shows of a tool result besides its content.
#[derive(Clone, Debug, Default)]
pub(crate) struct ResultDetail {
    pub summary: Option<ToolSummary>,
    pub diff: Option<String>,
}

/// A turn interrupted while the model was answering.
#[derive(Clone)]
pub(crate) struct InterruptedStep {
    pub attempt: AttemptId,
    pub resume: ResumePoint,
}

impl SessionLog {
    /// Restores `session` from `tape`, with the question it stopped at.
    pub fn restore(
        tape: SessionTape,
        session: &mut Session,
    ) -> Result<(Self, Option<QuestionCheckpoint>), RestoreError> {
        let records = tape.records(Seq(0))?;
        let seen = records
            .last()
            .map_or(Seq(0), |record| Seq(record.session.seq.0));
        let rewind_source = records.iter().find_map(|record| match &record.payload {
            Payload::Context(ContextPayload::RewindCreated(created)) => Some(created.source_number),
            _ => None,
        });
        let restored = agentor_core::project(&records)
            .map_err(|error| TapeError::Projection(error.to_string()))?
            .restore();
        let last_question = restored.last_question.map_or(0, |id| id.0);
        let interrupted = restored
            .interrupted_attempt
            .clone()
            .zip(restored.resume.clone())
            .map(|(attempt, resume)| InterruptedStep { attempt, resume });
        let question = restore_session(restored, session)?;
        Ok((
            Self {
                saved: tape.is_saved(),
                tape,
                seen,
                rewind_source,
                last_question,
                interrupted,
                owner: None,
                turn: None,
            },
            question,
        ))
    }

    pub(crate) fn rewind_source(&self) -> Option<i64> {
        self.rewind_source
    }

    pub(crate) fn is_persistent(&self) -> bool {
        self.saved
    }

    pub(crate) fn suggest_title(&self, title: &str) {
        if self.saved {
            self.tape.suggest_title(title);
        }
    }

    /// The captures of this conversation awaiting delivery.
    pub(crate) fn capture_outbox(&self) -> Option<CaptureOutbox> {
        self.saved.then(|| CaptureOutbox::new(self.tape.clone()))
    }

    /// The scope the session's next attempts are recorded in: its tape, the
    /// session's active goal, `executor` and the runtime command. `None` for a
    /// session that is not saved.
    pub(crate) fn external_actions(
        &self,
        session: &Session,
        executor: Option<&str>,
        command: Option<CommandId>,
    ) -> Option<ExternalActions> {
        self.saved
            .then(|| ExternalActions::for_session(self.tape.clone(), session, executor, command))
    }

    /// Takes the conversation for a turn or an idle change. A conversation
    /// another client is working in, or has changed since this session last
    /// read it, is refused.
    pub(crate) fn claim(&mut self) -> Result<(), SaveError> {
        if self.owner.is_some() {
            return Ok(());
        }
        let owner = self.tape.acquire()?;
        if self
            .tape
            .records(self.seen)?
            .iter()
            .any(|record| changes_session(&record.payload))
        {
            return Err(SaveError::Changed);
        }
        self.owner = Some(owner);
        Ok(())
    }

    /// Lets other clients work in the conversation: what is on the tape now is
    /// this session's own.
    pub(crate) fn release(&mut self) {
        if self.owner.is_none() {
            return;
        }
        match self.tape.head() {
            Ok(head) => self.seen = head,
            // The next claim sees this session's own records as foreign and
            // asks to reopen it, which reads them again.
            Err(error) => {
                agentor_diagnostics::warn!(event = "session_head_unavailable", %error);
            }
        }
        self.owner = None;
    }

    /// Writes a change made between turns while the conversation is owned.
    pub(crate) fn change<T, E: From<SaveError>>(
        &mut self,
        write: impl FnOnce() -> Result<T, E>,
    ) -> Result<T, E> {
        self.claim()?;
        let result = write();
        if self.turn.is_none() {
            self.release();
        }
        result
    }

    /// Records the start of a turn and returns the scope of its operations. A
    /// turn that continues from a saved `question` or was admitted from the
    /// queue is recorded as such. The turn owns the conversation until it ends.
    pub(crate) fn begin_turn(
        &mut self,
        actions: Option<ExternalActions>,
        question: Option<QuestionId>,
        resumable: bool,
    ) -> Result<Option<ExternalActions>, SaveError> {
        self.claim()?;
        // A turn that is not saved has an attempt too, but its tools do not
        // record theirs under it.
        let offered = actions.is_some();
        let mut actions = actions.unwrap_or_else(|| ExternalActions::new(self.tape.clone()));
        let attempt = match question.zip(self.owner.as_ref()) {
            Some((question, owner)) => actions.begin_continuation(question, owner),
            None => actions.begin_turn(None),
        };
        let attempt = match attempt {
            Ok(attempt) => attempt,
            Err(error) => {
                self.release();
                return Err(error.into());
            }
        };
        let mut recorder = TurnRecorder::new(actions.tape().clone());
        recorder.turn_started(attempt.id().clone());
        self.interrupted = None;
        self.turn = Some(OpenTurn {
            attempt,
            recorder,
            resumable,
            continuing_question: question.is_some(),
            at_request: false,
            invoked_tool: false,
            details: BTreeMap::new(),
        });
        Ok(offered.then_some(actions))
    }

    /// The number of the running turn's attempt.
    pub(crate) fn attempt(&self) -> Option<AttemptNumber> {
        self.turn.as_ref().map(|turn| turn.attempt.number())
    }

    /// An earlier continuation of the same question that left no settled
    /// outcome: its operations may already have run.
    pub(crate) fn interrupted_continuation(&self) -> Option<AttemptNumber> {
        self.turn.as_ref()?.attempt.interrupted()
    }

    /// Ends the running turn, with `entries` in the same transaction, and
    /// releases the conversation. Does nothing when no turn is running.
    pub(crate) fn end_turn(
        &mut self,
        status: ExternalActionStatus,
        entries: &[TapeEntry],
    ) -> Result<(), SaveError> {
        let Some(mut turn) = self.turn.take() else {
            self.release();
            return Ok(());
        };
        let ended = turn
            .recorder
            .flush()
            .map_err(SaveError::from)
            .and_then(|()| Ok(turn.attempt.finish_turn_with(status, entries)?));
        self.release();
        if ended.is_ok() {
            agentor_diagnostics::info!(event = "turn_saved");
        }
        ended
    }

    /// Ends the running turn as completed, with its verified goal and the
    /// memory capture it leaves. A capture that cannot be encoded is dropped:
    /// the memory is not worth the turn.
    pub(crate) fn complete_turn(
        &mut self,
        verified_goal: Option<&Goal>,
        capture: Option<&CaptureIntent>,
    ) -> Result<(), SaveError> {
        let mut entries = Vec::new();
        if let Some(turn) = &self.turn {
            let attempt = turn.attempt.id();
            if let Some(goal) = verified_goal {
                entries.push(TapeEntry::goal(&goal.snapshot(), Some(attempt))?);
            }
            if let Some(capture) = capture {
                match CaptureOutbox::entry(capture, attempt) {
                    Ok(entry) => entries.push(entry),
                    Err(error) => agentor_diagnostics::warn!(
                        event = "memory_capture_failed",
                        stage = "outbox_encode",
                        %error
                    ),
                }
            }
        }
        self.end_turn(ExternalActionStatus::Completed, &entries)
    }

    /// Leaves the running turn without an outcome: it was interrupted, or its
    /// state could not be saved. Recovery tells the cases apart by the records
    /// that are missing.
    pub(crate) fn leave_turn(&mut self) {
        if let Some(mut turn) = self.turn.take()
            && let Err(error) = turn.recorder.flush()
        {
            agentor_diagnostics::warn!(event = "turn_stream_not_recorded", %error);
        }
        self.release();
    }

    /// Whether the running turn can be continued from its model request.
    pub(crate) fn stands_at_request(&self) -> bool {
        self.turn.as_ref().is_some_and(|turn| turn.at_request)
    }

    /// The model request an earlier turn was interrupted at.
    pub(crate) fn interrupted_step(&self) -> Option<&InterruptedStep> {
        self.interrupted.as_ref()
    }

    /// Gives up the interrupted turn: it ends as cancelled and is not offered
    /// for continuation again.
    pub(crate) fn dismiss_interrupted(&mut self) -> Result<(), SaveError> {
        let Some(step) = self.interrupted.clone() else {
            return Ok(());
        };
        let tape = self.tape.clone();
        self.change(|| {
            ExternalActions::new(tape)
                .end_interrupted_turn(&step.attempt)
                .map_err(SaveError::from)
        })?;
        self.interrupted = None;
        Ok(())
    }

    /// The input that starts the turn.
    pub(crate) fn user_message(
        &mut self,
        text: &str,
        images: &[ImageRef],
    ) -> Result<(), SaveError> {
        self.record(|recorder| recorder.user_message(text, images))?;
        if let Some(turn) = &mut self.turn {
            turn.continuing_question = false;
        }
        Ok(())
    }

    /// Guidance admitted between two model requests.
    pub(crate) fn steering_admitted(
        &mut self,
        text: &str,
        images: &[ImageRef],
    ) -> Result<(), SaveError> {
        self.record(|recorder| recorder.steering_admitted(text, images))
    }

    pub(crate) fn tool_result(&mut self, result: &ToolResult, ok: bool) -> Result<(), SaveError> {
        let detail = ResultDetail {
            summary: (!ok).then(|| ToolSummary::Error {
                message: "interrupted".into(),
            }),
            diff: None,
        };
        self.record(|recorder| recorder.tool_result(result, ok, None, detail))
    }

    /// What clients show of the result of `call`, recorded with it.
    pub(crate) fn describe_result(&mut self, call: &str, detail: ResultDetail) {
        if let Some(turn) = &mut self.turn {
            turn.details.insert(call.to_owned(), detail);
        }
    }

    /// Whether the running turn has started a tool.
    pub(crate) fn invoked_tool(&self) -> bool {
        self.turn.as_ref().is_some_and(|turn| turn.invoked_tool)
    }

    /// Records what the turn reports of the dialogue.
    pub(crate) fn observe(&mut self, event: &TurnEvent<'_>) -> Result<(), SaveError> {
        let Some(turn) = &mut self.turn else {
            return Ok(());
        };
        match event {
            TurnEvent::StepAccepted(_) => {
                turn.at_request = false;
                turn.continuing_question = false;
            }
            TurnEvent::ToolStarted(_) => turn.invoked_tool = true,
            TurnEvent::ResultSubmitted {
                result,
                ok,
                elapsed,
            } => {
                let detail = turn
                    .details
                    .remove(&result.tool_call_id)
                    .unwrap_or_default();
                return Ok(turn
                    .recorder
                    .tool_result(result, *ok, Some(*elapsed), detail)?);
            }
            _ => {}
        }
        Ok(turn.recorder.observe(event)?)
    }

    /// The turn is about to ask the model. For a client that continues
    /// interrupted turns, records what the continuation must match.
    pub(crate) fn step_started(
        &mut self,
        resume: impl FnOnce() -> ResumePoint,
    ) -> Result<(), SaveError> {
        let Some(turn) = self
            .turn
            .as_mut()
            .filter(|turn| turn.resumable && !turn.continuing_question)
        else {
            return Ok(());
        };
        turn.recorder.step_started(resume())?;
        turn.at_request = true;
        Ok(())
    }

    /// Assigns the next question ID and ends the turn at the question before
    /// clients can see it.
    pub(crate) fn ask(
        &mut self,
        call_id: String,
        mut question: Question,
        assignment_attached: bool,
        skill_activation: Option<(String, String)>,
    ) -> Result<QuestionCheckpoint, SaveError> {
        let id = self
            .last_question
            .checked_add(1)
            .ok_or(SaveError::QuestionLimit)?;
        question.id = QuestionId(id);
        let checkpoint = QuestionCheckpoint {
            tool_call_id: call_id,
            question,
            answer: None,
            assignment_attached: Some(assignment_attached),
            skill_activation,
        };
        self.record(|recorder| recorder.question_asked(checkpoint.to_record()))?;
        self.last_question = id;
        self.end_turn(ExternalActionStatus::NeedsInput, &[])?;
        agentor_diagnostics::info!(
            event = "question_checkpointed",
            question_id = id,
            tool_call_id = checkpoint.tool_call_id,
            persisted = self.is_persistent()
        );
        Ok(checkpoint)
    }

    /// Validates and records an answer before the pending call consumes it.
    pub(crate) fn answer(
        &mut self,
        checkpoint: &mut QuestionCheckpoint,
        response: AnswerQuestion,
    ) -> Result<(), AnswerError> {
        if checkpoint.answer.is_some() {
            return Err(AnswerError::Answered);
        }
        checkpoint.question.validate_answer(&response)?;
        self.record(|recorder| recorder.question_answered(&response.answer))?;
        checkpoint.answer = Some(SavedAnswer::from(response.answer));
        agentor_diagnostics::info!(
            event = "question_answer_recorded",
            question_id = checkpoint.question.id.0,
            tool_call_id = checkpoint.tool_call_id,
            persisted = self.is_persistent()
        );
        Ok(())
    }

    /// The turn no longer continues from its question.
    pub(crate) fn question_dismissed(&mut self) -> Result<(), SaveError> {
        self.record(TurnRecorder::question_dismissed)
    }

    /// Saves the goal, in a turn or between turns.
    pub(crate) fn save_goal(&mut self, goal: &GoalSnapshot) -> Result<(), SaveError> {
        self.write(|attempt| TapeEntry::goal(goal, attempt))
    }

    /// Saves the summary now standing for the older history, or its removal.
    pub(crate) fn save_compaction(
        &mut self,
        summary: Option<&CompactionSnapshot>,
    ) -> Result<(), SaveError> {
        self.write(|attempt| TapeEntry::compaction(summary, attempt))
    }

    fn write(
        &mut self,
        entry: impl FnOnce(Option<&AttemptId>) -> Result<TapeEntry, TapeError>,
    ) -> Result<(), SaveError> {
        let tape = self.tape.clone();
        if let Some(turn) = &mut self.turn {
            turn.recorder.flush()?;
            tape.commit(&[entry(Some(turn.attempt.id()))?])?;
            return Ok(());
        }
        self.change(|| {
            tape.commit(&[entry(None)?])?;
            Ok(())
        })
    }

    fn record(
        &mut self,
        write: impl FnOnce(&mut TurnRecorder) -> Result<(), TapeError>,
    ) -> Result<(), SaveError> {
        match &mut self.turn {
            Some(turn) => Ok(write(&mut turn.recorder)?),
            None => Ok(()),
        }
    }
}

/// Whether a record written by another client makes this session's memory of
/// the conversation stale.
fn changes_session(payload: &Payload) -> bool {
    use agentor_protocol::ContextPayload;
    match payload {
        Payload::Dialogue(_)
        | Payload::Turn(_)
        | Payload::Model(_)
        | Payload::Tools(_)
        | Payload::Goal(_) => true,
        Payload::Context(context) => matches!(
            context,
            ContextPayload::ContinuationUsed(_)
                | ContextPayload::CompactionInstalled(_)
                | ContextPayload::CompactionCleared(_)
        ),
        _ => false,
    }
}

fn restore_session(
    restored: RestoredSession,
    session: &mut Session,
) -> Result<Option<QuestionCheckpoint>, RestoreError> {
    let question = restored.question.map(QuestionCheckpoint::from);
    if let Some(checkpoint) = &question {
        // The history at the question includes the step that asked it: the
        // assistant message with its whole batch and the results before the
        // question.
        let history = restored
            .question_history
            .ok_or(RestoreError::MissingQuestionStep)?;
        session.restore_at_question(history.messages, &checkpoint.tool_call_id)?;
    } else {
        session.restore_history(restored.history.messages)?;
    }
    if let Some(compaction) = restored.compaction {
        session.restore_compaction(compaction)?;
    }
    if let Some(goal) = restored.goal {
        let snapshot: GoalSnapshot =
            serde_json::from_value(goal).map_err(|error| RestoreError::Goal(error.to_string()))?;
        session.set_goal(
            Goal::from_snapshot(snapshot).map_err(|error| RestoreError::Goal(error.to_string()))?,
        );
    }
    Ok(question)
}
