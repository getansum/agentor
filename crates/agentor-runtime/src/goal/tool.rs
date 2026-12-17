//! Model-facing operations on the current conversation's goal.

use agentor_core::{Goal, GoalId, GoalRevision, GoalSpec, GoalVerification, Session};
use agentor_model::{ToolCall, ToolDefinition};
use serde::Deserialize;
use serde_json::{Map, Value, json};

use super::{GoalSnapshot, GoalStatus, new_goal};
use crate::journal::{ExternalAction, ExternalActionKind, ExternalActionStatus, ExternalActions};

pub(crate) const NAME: &str = "session_goal";

pub(crate) fn definition() -> ToolDefinition {
    ToolDefinition {
        name: NAME.into(),
        description: Some(concat!(
            "Maintain the single durable goal for this conversation. For substantive work, set a concise, verifiable ",
            "user outcome and fixed acceptance criteria (constraints) before starting. The original request is captured verbatim. ",
            "Keep it through side questions, pauses, failed checks, and changes to the plan. Skip it for simple questions. ",
            "Use get for the authoritative state when needed; old tool results and summaries may be stale. ",
            "Actions: get shows the fixed assignment; checks lists recorded processes; start needs outcome; revise changes only the working specification; continue attaches an existing assignment to this turn (not for side questions). ",
            "verify needs id, revision, passed, and concrete evidence for the actual user outcome, not just closed tasks. For command-based checks include the journal check_ids; their outcomes are validated independently. ",
            "For a bound assignment, list concrete coverage in order: original outcome then every fixed acceptance criterion. Read the original request before verifying. Complete requests the gate to commit at model Stop. ",
            "After a failed check, fix the problem and verify again if possible; otherwise keep the goal active. ",
            "Cancellation of bound work is an operator action. For needed input use question; for an objective blocker use blocked with concrete evidence, never for merely unfinished work."
        ).into()),
        parameters: Map::from_iter([
            ("type".into(), json!("object")),
            ("additionalProperties".into(), json!(false)),
            ("required".into(), json!(["action"])),
            ("properties".into(), json!({
                "action": {"enum": ["get", "checks", "start", "revise", "verify", "complete", "cancel", "continue", "blocked"]},
                "id": {"type": "integer", "minimum": 1},
                "revision": {"type": "integer", "minimum": 1},
                "outcome": {"type": "string", "description": "The requested result, in the user's language."},
                "check_ids": {"type":"array","maxItems":16,"uniqueItems":true,"items":{"type":"integer","minimum":1}},
                "passed": {"type": "boolean"},
                "evidence": {"type": "string", "maxLength": 4096},
                "coverage": {"type": "array", "maxItems": 13, "items": {"type": "string", "maxLength": 512}},
                "constraints": {"type": "array", "items": {"type": "string"}}
            })),
        ]),
    }
}

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
enum Request {
    Get,
    Checks,
    Continue {
        id: GoalId,
        revision: GoalRevision,
    },
    Blocked {
        id: GoalId,
        revision: GoalRevision,
        evidence: String,
    },
    Start {
        outcome: String,
        #[serde(default)]
        constraints: Vec<String>,
    },
    Revise {
        id: GoalId,
        revision: GoalRevision,
        outcome: String,
        constraints: Vec<String>,
    },
    Verify {
        id: GoalId,
        revision: GoalRevision,
        passed: bool,
        evidence: String,
        #[serde(default)]
        coverage: Vec<String>,
        #[serde(default)]
        check_ids: Vec<i64>,
    },
    Complete {
        id: GoalId,
        revision: GoalRevision,
    },
    Cancel {
        id: GoalId,
        revision: GoalRevision,
    },
}

/// Returns the current state even after an error, so a stale call can recover.
pub(crate) fn invoke(
    session: &mut Session,
    call: &ToolCall,
    journal: Option<&ExternalActions>,
    persist: impl FnOnce(&GoalSnapshot) -> Result<(), String>,
) -> (Value, Option<GoalSnapshot>) {
    let before = session.goal().map(Goal::snapshot);
    let request = serde_json::from_value::<Request>(Value::Object(call.arguments.clone()));
    if matches!(&request, Ok(Request::Checks)) {
        return (
            match checks(journal, before.as_ref()) {
                Ok(checks) => {
                    json!({"goal": before, "checks": checks.into_iter().rev().take(32).collect::<Vec<_>>() })
                }
                Err(error) => json!({"error": error, "goal": before}),
            },
            None,
        );
    }
    let start = matches!(&request, Ok(Request::Start { .. }));
    let result = request
        .map_err(|error| error.to_string())
        .and_then(|request| apply(before.as_ref(), request, journal))
        .and_then(|next| {
            let Some(mut goal) = next else {
                return Ok(None);
            };
            if start && let Some(message) = session.current_user_request() {
                goal.bind_assignment(message.to_owned());
            }
            let snapshot = goal.snapshot();
            persist(&snapshot)?;
            session.set_goal(goal);
            Ok(Some(snapshot))
        });
    match result {
        Ok(Some(goal)) => (json!({"goal": goal}), Some(goal)),
        Ok(None) => (json!({"goal": before}), None),
        Err(error) => (json!({"error": error, "goal": before}), None),
    }
}

fn apply(
    previous: Option<&GoalSnapshot>,
    request: Request,
    journal: Option<&ExternalActions>,
) -> Result<Option<Goal>, String> {
    match request {
        Request::Get | Request::Checks => Ok(None),
        Request::Blocked {
            id,
            revision,
            evidence,
        } => {
            require_active(previous, id, revision)?;
            if evidence.trim().is_empty() || evidence.len() > 4096 {
                return Err("provide concrete blocker evidence (1–4096 UTF-8 bytes)".into());
            }
            Ok(None)
        }
        Request::Continue { id, revision } => {
            require_active(previous, id, revision)?;
            Ok(None)
        }
        Request::Start {
            outcome,
            constraints,
        } => {
            if previous.is_some_and(|goal| goal.status == GoalStatus::Active) {
                return Err("an active goal already exists; revise or cancel it first".into());
            }
            new_goal(previous.map(|goal| goal.id), spec(outcome, constraints)?)
                .map(Some)
                .map_err(|error| error.to_string())
        }
        Request::Revise {
            id,
            revision,
            outcome,
            constraints,
        } => {
            let mut goal = current(previous, id)?;
            let spec = spec(outcome, constraints)?;
            if goal.spec() == &spec
                && goal.revision() == revision
                && goal.status() == GoalStatus::Active
            {
                return Ok(None);
            }
            goal.replace_spec(revision, spec)
                .map_err(|error| error.to_string())?;
            Ok(Some(goal))
        }
        Request::Verify {
            id,
            revision,
            passed,
            evidence,
            coverage,
            check_ids,
        } => {
            let mut goal = current(previous, id)?;
            let evidence = evidence.trim();
            if evidence.is_empty() || evidence.len() > 4096 {
                return Err("verification evidence must contain 1–4096 UTF-8 bytes".into());
            }
            if coverage.len() > 13
                || coverage
                    .iter()
                    .any(|text| text.trim().is_empty() || text.len() > 512)
            {
                return Err("invalid per-criterion coverage".into());
            }
            if passed
                && let Some(assignment) = previous.and_then(|goal| goal.assignment.as_ref())
                && coverage.len() != 1 + assignment.acceptance.constraints.len()
            {
                return Err("passing verification requires coverage of the original outcome and every fixed acceptance criterion".into());
            }
            validate_checks(journal, previous, &check_ids, passed)?;
            goal.verify(
                revision,
                GoalVerification {
                    passed,
                    evidence: evidence.into(),
                    coverage,
                    check_ids,
                },
            )
            .map_err(|error| error.to_string())?;
            Ok(Some(goal))
        }
        Request::Complete { id, revision } => {
            require_active(previous, id, revision)?;
            if !previous.is_some_and(|goal| {
                goal.revision == revision
                    && goal.verification.as_ref().is_some_and(|check| check.passed)
            }) {
                return Err("completion requires passing verification for the current goal revision; fix failed checks before retrying".into());
            }
            if let Some(verification) = previous.and_then(|goal| goal.verification.as_ref()) {
                validate_checks(journal, previous, &verification.check_ids, true)?;
            }
            Ok(None) // Only the stop boundary may commit a model completion request.
        }
        Request::Cancel { id, revision } => {
            let mut goal = current(previous, id)?;
            if goal.has_assignment() && goal.revision() == revision {
                return Err("only the operator can cancel a bound assignment".into());
            }
            goal.cancel(revision).map_err(|error| error.to_string())?;
            Ok(Some(goal))
        }
    }
}

fn checks(
    journal: Option<&ExternalActions>,
    goal: Option<&GoalSnapshot>,
) -> Result<Vec<ExternalAction>, String> {
    let goal = goal
        .filter(|goal| goal.status == GoalStatus::Active)
        .ok_or("no active goal")?;
    let journal = journal.ok_or("this session has no operation journal")?;
    let mut actions = journal.actions().map_err(|error| error.to_string())?;
    actions.retain(|action| {
        action.goal == Some((goal.id, goal.revision))
            && matches!(
                action.kind,
                ExternalActionKind::Exec | ExternalActionKind::Shell
            )
    });
    Ok(actions)
}

pub(super) fn validate_checks(
    journal: Option<&ExternalActions>,
    goal: Option<&GoalSnapshot>,
    ids: &[i64],
    passed: bool,
) -> Result<(), String> {
    if ids.is_empty() {
        if journal.is_some() && passed {
            return Err("a passing verification requires check_ids from the operation journal; for a non-executable criterion request operator confirmation".into());
        }
        return Ok(());
    }
    let unique: std::collections::BTreeSet<_> = ids.iter().copied().collect();
    if ids.len() > 16 || unique.len() != ids.len() {
        return Err("provide at most 16 distinct check IDs".into());
    }
    let actions = checks(journal, goal)?;
    let mut all_passed = true;
    for id in ids {
        let action = actions
            .iter()
            .find(|action| action.id == *id)
            .ok_or_else(|| format!("check #{id} is not a process in the current goal revision"))?;
        if passed
            && goal
                .and_then(|goal| goal.checks_after)
                .is_some_and(|floor| *id <= floor)
        {
            return Err(format!(
                "check #{id} predates a later operation; verify the current result"
            ));
        }
        match action.status {
            ExternalActionStatus::Exited { success, exit_code } => {
                all_passed &= success && exit_code == Some(0)
            }
            _ => return Err(format!("check #{id} has no recorded exit")),
        }
    }
    if passed != all_passed {
        return Err("reported verification disagrees with the recorded check exits".into());
    }
    if passed && goal.is_some_and(|goal| goal.assignment.is_some()) {
        // We cannot tell a foreground check from a command that rewrites the
        // deliverable. Do not accept a set that omits a later command.
        if actions
            .last()
            .is_some_and(|latest| !unique.contains(&latest.id))
        {
            return Err(
                "verification must include the latest command in this goal revision".into(),
            );
        }
    }
    Ok(())
}

fn require_active(
    previous: Option<&GoalSnapshot>,
    id: GoalId,
    revision: GoalRevision,
) -> Result<(), String> {
    let goal = current(previous, id)?;
    if goal.revision() != revision || goal.status() != GoalStatus::Active {
        return Err("not the current active goal revision".into());
    }
    Ok(())
}

fn current(previous: Option<&GoalSnapshot>, id: GoalId) -> Result<Goal, String> {
    let snapshot = previous
        .filter(|goal| goal.id == id)
        .ok_or("goal ID does not match the current goal")?;
    Goal::from_snapshot(snapshot.clone()).map_err(|error| error.to_string())
}

fn spec(outcome: String, constraints: Vec<String>) -> Result<GoalSpec, String> {
    let outcome = outcome.trim().to_owned();
    let constraints: Vec<_> = constraints
        .into_iter()
        .map(|value| value.trim().to_owned())
        .collect();
    if outcome.is_empty() || constraints.iter().any(String::is_empty) {
        return Err("the goal outcome and each constraint must be nonempty".into());
    }
    if outcome.len() > 512
        || constraints.len() > 12
        || constraints.iter().map(String::len).sum::<usize>() > 1536
    {
        return Err("keep the outcome within 512 UTF-8 bytes and the constraints within 12 entries and 1536 bytes total".into());
    }
    Ok(GoalSpec {
        outcome,
        constraints,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_failed_save_does_not_publish_a_goal_or_consume_its_id() {
        let mut session = Session::new("fixture".into(), String::new(), Vec::new());
        let call = ToolCall {
            id: "start".into(),
            name: NAME.into(),
            arguments: Map::from_iter([
                ("action".into(), json!("start")),
                ("outcome".into(), json!("Restore dialogue")),
            ]),
        };
        let (data, changed) = invoke(
            &mut session,
            &call,
            None,
            |_| Err("journal conflict".into()),
        );
        assert_eq!(data, json!({"error": "journal conflict", "goal": null}));
        assert!(changed.is_none());
        assert!(session.goal().is_none());

        let (_, changed) = invoke(&mut session, &call, None, |_| Ok(()));
        assert_eq!(changed.unwrap().id, GoalId(1));
    }
}
