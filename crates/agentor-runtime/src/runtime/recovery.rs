//! Desktop resumes only at a committed model-request boundary. The marker is
//! removed before dispatching a tool batch and replaced after its results commit.
use super::*;

#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub(crate) struct RecoveryMarker {
    pub attempt: i64,
    pub model: String,
    pub policy: String,
    pub assignment: bool,
    pub skill: Option<(String, String)>,
}

impl RecoveryMarker {
    pub(super) fn matches(&self, session: &Session, dispatcher: &Dispatcher) -> bool {
        self.model == session.model() && self.policy == format!("{:?}", dispatcher.policy())
    }
}

impl SessionHandle {
    /// Start the saved model step, if any, without resubmitting input or tools.
    pub fn try_resume_interrupted_with_progress(
        &self,
        progress: impl for<'a> FnMut(Progress<'a>) -> io::Result<()> + Send + 'static,
    ) -> Result<Option<RunningTurn>, RuntimeError> {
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
            progress,
        )
        .map(Some)
    }
}

impl LiveSession {
    pub(super) fn can_resume(&self) -> Result<bool, RuntimeError> {
        if !self.restored || self.pending.is_some() || self.failed {
            return Ok(false);
        }
        let Some(marker) = self.checkpoints.recovery_marker() else {
            return Ok(false);
        };
        if !marker.matches(&self.session, &self.dispatcher) {
            return Ok(false);
        }
        let Some(scope) = self.checkpoints.external_actions(&self.session, None, None) else {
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
            action.id == marker.attempt && action.status == ExternalActionStatus::OutcomeUnknown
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
