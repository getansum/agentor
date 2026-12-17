use std::{error::Error, io::Write};

use agentor_runtime::{RuntimeError, SessionHandle, goal};
use agentor_tui::{TerminalEvent, TerminalRenderer};

const NO_GOAL: &str = "No goal set. Use /goal <outcome> to set one.";

pub(super) use goal::GoalTransition as Transition;

pub(super) fn show(session: &SessionHandle, output: &mut impl Write) -> Result<(), Box<dyn Error>> {
    let summary = match session.goal()? {
        Some(goal) => format!(
            "Goal #{} (revision {}, {:?}): {}",
            goal.id.0, goal.revision.0, goal.status, goal.spec.outcome
        ),
        None => NO_GOAL.into(),
    };
    Ok(TerminalRenderer::new(output).render(TerminalEvent::Result(&summary))?)
}

pub(super) fn set(
    outcome: &str,
    session: &SessionHandle,
    output: &mut impl Write,
) -> Result<(), Box<dyn Error>> {
    session.set_goal(outcome)?;
    Ok(TerminalRenderer::new(output).render(TerminalEvent::Result("Goal updated."))?)
}

pub(super) fn transition(
    transition: Transition,
    argument: &str,
    session: &SessionHandle,
    output: &mut impl Write,
) -> Result<(), Box<dyn Error>> {
    let mut renderer = TerminalRenderer::new(output);
    if !argument.trim().is_empty() {
        let usage = match transition {
            Transition::Complete => "Usage: /goal-complete",
            Transition::Cancel => "Usage: /goal-cancel",
        };
        renderer.render(TerminalEvent::Error(usage))?;
        return Ok(());
    }
    let confirmation = match transition {
        Transition::Complete => "Goal completed.",
        Transition::Cancel => "Goal cancelled.",
    };
    match session.transition_goal(transition) {
        Ok(Some(_)) => renderer.render(TerminalEvent::Result(confirmation))?,
        Ok(None) => renderer.render(TerminalEvent::Result(NO_GOAL))?,
        Err(error @ RuntimeError::Goal(_)) => {
            renderer.render(TerminalEvent::Error(&error.to_string()))?
        }
        Err(error) => return Err(error.into()),
    }
    Ok(())
}
