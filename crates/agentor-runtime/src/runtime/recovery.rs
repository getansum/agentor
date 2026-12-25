//! Desktop resumes only at a recorded model request: any later change of the
//! dialogue leaves the interrupted turn without a point to continue from.
use super::*;

use agentor_protocol::ResumePoint;

fn matches_session(resume: &ResumePoint, session: &Session, dispatcher: &Dispatcher) -> bool {
    resume.model == session.model() && resume.policy == format!("{:?}", dispatcher.policy())
}

impl SessionHandle {
    /// Start the saved model step, if any, without resubmitting input or tools.
    pub fn try_resume_interrupted(&self) -> Result<Option<RunningTurn>, RuntimeError> {
        {
            let state = self
                .inner
                .state
                .try_lock()
                .map_err(|_| RuntimeError::Busy)?;
            let state = state.as_ref().ok_or(RuntimeError::Closed)?;
            if !state.can_resume()? {
                return Ok(None);
            }
        }
        self.enqueue(
            TurnCommand::Recover,
            false,
            CancelRecovery::KeepCheckpoint,
            (None, None),
        )
        .map(Some)
    }
}

impl LiveSession {
    pub(super) fn can_resume(&self) -> Result<bool, RuntimeError> {
        if !self.restored || self.pending.is_some() || self.failed {
            return Ok(false);
        }
        let Some(step) = self.log.interrupted_step() else {
            return Ok(false);
        };
        if !matches_session(&step.resume, &self.session, &self.dispatcher) {
            return Ok(false);
        }
        let Some(scope) = self.log.external_actions(&self.session, None, None) else {
            return Ok(false);
        };
        let actions = scope
            .actions()
            .map_err(|error| RuntimeError::Persistence(error.to_string()))?;
        let current = actions.iter().rev().find(|action| {
            matches!(
                action.kind,
                ExternalActionKind::Turn | ExternalActionKind::ContinueTurn
            )
        });
        if !current.is_some_and(|action| {
            action.id == step.attempt && action.status == ExternalActionStatus::OutcomeUnknown
        }) {
            return Ok(false);
        }
        Ok(!actions.iter().any(|action| {
            !matches!(
                action.kind,
                ExternalActionKind::Turn
                    | ExternalActionKind::ContinueTurn
                    | ExternalActionKind::QueuedTurn
            ) && matches!(
                action.status,
                ExternalActionStatus::OutcomeUnknown
                    | ExternalActionStatus::EffectsUnconfirmed
                    | ExternalActionStatus::NeedsInput
            )
        }))
    }
}
