use std::{error::Error, io::Write};

use agentor_runtime::goal::{CriterionStatus, GoalSnapshot, GoalStatus};
use agentor_runtime::{RuntimeError, SessionHandle, goal};
use agentor_tui::{GoalLine, Mark, TerminalEvent, TerminalRenderer};

pub(super) fn line(goal: &GoalSnapshot) -> GoalLine {
    let single = |text: &str| text.split_whitespace().collect::<Vec<_>>().join(" ");
    let criteria: Vec<_> = goal
        .criteria()
        .map(|(text, status, _)| {
            let mark = match status {
                CriterionStatus::Pending => Mark::Pending,
                CriterionStatus::InProgress => Mark::Working,
                CriterionStatus::Verified => Mark::Verified,
                CriterionStatus::Failed => Mark::Failed,
                CriterionStatus::Blocked => Mark::Blocked,
            };
            (mark, single(text))
        })
        .collect();
    let state = match goal.status {
        GoalStatus::Completed => Mark::Verified,
        GoalStatus::Cancelled => Mark::Cancelled,
        GoalStatus::Active if goal.verification.as_ref().is_some_and(|v| !v.passed) => Mark::Failed,
        GoalStatus::Active
            if !criteria.is_empty() && criteria.iter().all(|(m, _)| *m == Mark::Verified) =>
        {
            Mark::Working
        }
        GoalStatus::Active => Mark::Active,
    };
    GoalLine {
        id: goal.id.0,
        title: single(&goal.spec.outcome),
        state,
        criteria,
    }
}

#[test]
fn revised_goal_shows_current_work_without_replacing_acceptance() {
    let goal: GoalSnapshot = serde_json::from_value(serde_json::json!({
        "id":3, "revision":2, "status":"active",
        "spec":{"outcome":"P1: freshness", "constraints":[]},
        "assignment":{"user_request":"P0 and P1", "acceptance":{
            "outcome":"P0", "constraints":["Keep retries bounded"]
        }}
    }))
    .unwrap();
    let label = line(&goal);
    assert_eq!(label.title, "P1: freshness");
    assert_eq!(label.criteria[0].1, "Keep retries bounded");
}

const NO_GOAL: &str = "No goal set. Use /goal <outcome> to set one.";

pub(super) use goal::GoalTransition as Transition;

pub(super) fn show(session: &SessionHandle, output: &mut impl Write) -> std::io::Result<()> {
    let snapshot = session.subscribe_goal().borrow().clone();
    let summary = match &snapshot {
        Some(goal) => format!(
            "Goal #{} (revision {}, {:?}): {}",
            goal.id.0, goal.revision.0, goal.status, goal.spec.outcome
        ),
        None => NO_GOAL.into(),
    };
    let mut renderer = TerminalRenderer::new(output);
    renderer.render(TerminalEvent::Result(&summary))?;
    if let Some(goal) = snapshot {
        if goal.acceptance().outcome != goal.spec.outcome {
            renderer.render(TerminalEvent::Result(&format!(
                "Original goal: {}",
                goal.acceptance().outcome
            )))?;
        }
        for (index, (text, status, evidence)) in goal.criteria().enumerate() {
            let detail = if evidence.is_empty() {
                String::new()
            } else {
                format!(" · {evidence}")
            };
            renderer.render(TerminalEvent::Result(&format!(
                "  {}. {status:?} · {text}{detail}",
                index + 1
            )))?;
        }
    }
    Ok(())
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
