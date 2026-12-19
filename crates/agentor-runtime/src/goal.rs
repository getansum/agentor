//! Goal mutations shared by client adapters and the embedded session.

pub(crate) mod gate;
pub(crate) mod tool;

pub use agentor_core::{CriterionStatus, GoalSnapshot, GoalStatus};
use agentor_core::{Goal, GoalError, GoalId, GoalSpec, Session};

#[derive(Clone, Copy)]
pub enum GoalTransition {
    Complete,
    Cancel,
}

#[derive(Debug, thiserror::Error)]
pub enum GoalUpdateError {
    #[error("goal ID limit reached")]
    IdLimit,
    #[error("goal outcome cannot be empty")]
    EmptyOutcome,
    #[error(transparent)]
    Goal(#[from] GoalError),
}

pub fn set_outcome(session: &mut Session, outcome: &str) -> Result<GoalSnapshot, GoalUpdateError> {
    let outcome = outcome.trim();
    if outcome.is_empty() {
        return Err(GoalUpdateError::EmptyOutcome);
    }
    if let Some(goal) = session
        .goal_mut()
        .filter(|goal| goal.status() == GoalStatus::Active)
    {
        goal.replace_spec(
            goal.revision(),
            GoalSpec {
                outcome: outcome.into(),
                constraints: goal.spec().constraints.clone(),
            },
        )?;
        return Ok(goal.snapshot());
    }
    create(
        session,
        GoalSpec {
            outcome: outcome.into(),
            constraints: Vec::new(),
        },
    )
}

fn create(session: &mut Session, spec: GoalSpec) -> Result<GoalSnapshot, GoalUpdateError> {
    let goal = new_goal(session.goal().map(Goal::id), spec)?;
    let snapshot = goal.snapshot();
    session.set_goal(goal);
    Ok(snapshot)
}

fn new_goal(previous: Option<GoalId>, spec: GoalSpec) -> Result<Goal, GoalUpdateError> {
    let id = previous
        .map_or(Some(1), |id| id.0.checked_add(1))
        .ok_or(GoalUpdateError::IdLimit)?;
    Ok(Goal::new(GoalId(id), spec))
}

pub fn transition(
    session: &mut Session,
    transition: GoalTransition,
) -> Result<Option<GoalSnapshot>, GoalError> {
    let Some(goal) = session.goal_mut() else {
        return Ok(None);
    };
    match transition {
        GoalTransition::Complete => goal.complete(goal.revision())?,
        GoalTransition::Cancel => goal.cancel(goal.revision())?,
    };
    Ok(Some(goal.snapshot()))
}
