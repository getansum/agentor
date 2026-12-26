//! Checks whether a saved turn can repeat its model request without repeating tools.

use agentor_core::{Session, SessionError};
use agentor_protocol::ResumePoint;

use super::{Execution, SaveError, SessionLog};
use crate::{
    session_store::{ExternalAction, ExternalActionKind as Kind, ExternalActionStatus as Status},
    tools::Dispatcher,
};

/// Selects the interrupted model step, not a saved question or an unfinished
/// tool batch. Call with the conversation claimed before admitting a new turn.
/// `allow_worker` may accept an unsettled worker turn that the host is tracking
/// independently; it cannot waive any other uncertain effects.
pub(crate) fn resumable_model_step(
    log: &SessionLog,
    session: &Session,
    dispatcher: &Dispatcher,
    allow_worker: impl Fn(&ExternalAction) -> bool,
) -> Result<Option<ResumePoint>, SaveError> {
    let Some(step) = log.interrupted_step() else {
        return Ok(None);
    };
    if step.resume.model != session.model()
        || step.resume.policy != format!("{:?}", dispatcher.policy())
    {
        return Ok(None);
    }
    let Some(scope) = log.external_actions(session, None, None) else {
        return Ok(None);
    };
    let actions = scope.reviewed()?;
    let current = actions
        .iter()
        .rev()
        .find(|(action, _)| matches!(action.kind, Kind::Turn | Kind::ContinueTurn));
    if !current.is_some_and(|(action, _)| {
        action.id == step.attempt && action.status == Status::OutcomeUnknown
    }) {
        return Ok(None);
    }
    let blocked = actions.iter().any(|(action, unresolved)| {
        *unresolved
            && !matches!(
                action.kind,
                Kind::Turn | Kind::ContinueTurn | Kind::QueuedTurn
            )
            && !(action.kind == Kind::AgentTurn && allow_worker(action))
    });
    Ok((!blocked).then(|| step.resume.clone()))
}

impl Execution {
    /// Enter the model phase with the completed prefix, restoring the turn's
    /// skill and assignment attachment but none of its old tool work.
    pub(crate) fn resume_model_step(
        &mut self,
        session: &mut Session,
        dispatcher: &mut Dispatcher,
        resume: ResumePoint,
    ) -> Result<(), SessionError> {
        session.resume_model_request()?;
        dispatcher.reset_turn();
        if let Some(skill) = resume.skill {
            dispatcher.activate_skill((skill.id, skill.instructions));
        }
        *self = Self::default();
        if resume.assignment {
            self.resume_wakeup(session);
        }
        Ok(())
    }
}
