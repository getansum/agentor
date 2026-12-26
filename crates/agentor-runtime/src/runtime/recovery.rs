//! Resume only at a recorded model request, without replaying tools.
use super::*;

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
        let delegate = self.dispatcher.delegation().and_then(|delegation| {
            agentor_team::coordination::host::model_delegation(delegation.host.as_ref())
        });
        Ok(crate::execution::resumable_model_step(
            &self.log,
            &self.session,
            &self.dispatcher,
            |action| delegate.is_some_and(|delegate| delegate.tracks_recovered_worker(action)),
        )?
        .is_some())
    }
}
