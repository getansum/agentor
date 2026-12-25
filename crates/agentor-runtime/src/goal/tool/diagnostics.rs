//! Advisory evidence diagnostics. Verification always checks the recorded attempts again.
use super::*;
use std::collections::BTreeMap;

/// Explain local prerequisites, not authorization: the host checks dependencies
/// separately and the stop boundary must revalidate the recorded evidence.
pub(super) fn describe(
    data: &mut Value,
    goal: Option<&GoalSnapshot>,
    attempts: Option<&ExternalActions>,
    workspace: Option<&Workspace>,
) {
    let Some(goal) = goal.filter(|g| g.status == GoalStatus::Active) else {
        data["allowed_actions"] = json!(["get", "start"]);
        data["verification_readiness"] =
            json!({"ready_to_complete":false,"blocker":"no active goal"});
        data["next_step"] = json!("Start a goal with outcome and title; omit id and revision.");
        return;
    };
    let mut actions = vec!["get", "revise", "continue", "blocked", "verify"];
    if attempts.is_some() {
        actions.push("checks");
    }
    if !goal.acceptance().constraints.is_empty() || !goal.spec.constraints.is_empty() {
        actions.push("progress");
    }
    let blocker = crate::goal::gate::eligible(goal, attempts, workspace).err();
    if blocker.is_none() {
        actions.push("complete");
    }
    let mut fields = vec!["id", "revision", "passed", "evidence"];
    let expected = goal
        .assignment
        .as_ref()
        .map_or(0, |a| a.acceptance.constraints.len() + 1);
    if expected > 0 {
        fields.push("coverage");
    }
    if workspace.is_some() {
        fields.push("sources");
    }
    data["allowed_actions"] = json!(actions);
    data["verification_readiness"] = json!({
        "ready_to_complete":blocker.is_none(),
        "blocker":blocker,
        "passing_verify_requires":fields,
        "expected_coverage_entries":expected,
        "coverage_order":"Original outcome first, then original acceptance constraints, not the revised plan.",
        "checks_after":goal.checks_after,
        "check_ids":if workspace.is_some() || attempts.is_none() {"omit"} else {"optional; cite relevant eligible_check_ids only"},
        "complete_requires":"Passing verification, resolved dependencies and a final turn-end check."
    });
    data["next_step"] = json!(if blocker.is_none() {
        "If finished, request complete with current id and revision."
    } else if goal.verification.as_ref().is_some_and(|v| v.passed) {
        "Resolve the blocker and recheck evidence before requesting complete."
    } else if workspace.is_some() {
        "Verify with exact current sources and no check_ids when ready."
    } else if attempts.is_some() {
        "Inspect checks before citing command results in verify."
    } else {
        "Verify with evidence when ready."
    });
}

/// The same bounded page and freshness rules as an unfiltered checks call.
pub(super) fn recent_checks(
    data: &mut Value,
    goal: Option<&GoalSnapshot>,
    attempts: Option<&ExternalActions>,
) {
    let readiness = &mut data["verification_readiness"];
    let result = check_history(attempts, goal).and_then(|history| {
        let (page, next) = check_page(&history, None, &[]);
        readiness["next_before_check_id"] = json!(next);
        eligibility(readiness, goal, &page)
    });
    if let Err(error) = result {
        readiness["checks_error"] = json!(error);
    }
}

/// Offer an exact retry only when removing the goal selector fixes the request.
pub(super) fn goal_read_retry(args: &Map<String, Value>) -> Option<Value> {
    if !matches!(
        args.get("action").and_then(Value::as_str),
        Some("get" | "checks")
    ) || !(args.contains_key("id") || args.contains_key("revision"))
    {
        return None;
    }
    let mut retry = args.clone();
    retry.remove("id");
    retry.remove("revision");
    let retry = Value::Object(retry);
    match serde_json::from_value::<Request>(retry.clone()).ok()? {
        Request::Get {} => {}
        Request::Checks {
            before_check_id,
            check_ids,
        } => {
            distinct_ids(&check_ids).ok()?;
            if before_check_id.is_some_and(|id| id <= 0) {
                return None;
            }
        }
        _ => return None,
    }
    Some(json!({"name":NAME,"arguments":retry}))
}

pub(super) fn eligibility(
    data: &mut Value,
    goal: Option<&GoalSnapshot>,
    page: &[&ExternalAction],
) -> Result<(), String> {
    let goal = goal.ok_or("no active goal")?;
    let mut eligible = vec![];
    let mut stale = vec![];
    let mut stale_reasons = BTreeMap::new();
    let mut unknown = vec![];
    for action in page {
        if action.status == ExternalActionStatus::OutcomeUnknown {
            unknown.push(action.number());
        }
        let reason = if action.goal != Some((goal.id, goal.revision)) {
            Some("different_goal_revision")
        } else if goal
            .checks_after
            .is_some_and(|floor| action.number() <= floor)
        {
            Some("predates_later_operation")
        } else {
            None
        };
        if let Some(reason) = reason {
            stale.push(action.number());
            stale_reasons.insert(action.number(), reason);
        } else if matches!(
            action.status,
            ExternalActionStatus::Exited {
                success: true,
                exit_code: Some(0)
            }
        ) {
            eligible.push(action.number());
        }
    }
    data["eligible_check_ids"] = json!(eligible);
    data["stale_check_ids"] = json!(stale);
    data["stale_check_reasons"] = json!(stale_reasons);
    data["unknown_check_ids"] = json!(unknown);
    Ok(())
}

pub(super) fn progress(data: &mut Value, goal: Option<&GoalSnapshot>) {
    if let Some(goal) = goal {
        data["recovery"]["criterion_ids"] = json!({
            "acceptance": (1..=goal.acceptance().constraints.len()).collect::<Vec<_>>(),
            "plan": (1..=goal.spec.constraints.len()).collect::<Vec<_>>(),
        });
    }
}

/// Inspect raw fields even if deserialization stopped at the first missing one.
pub(super) fn verify(
    data: &mut Value,
    args: &Map<String, Value>,
    goal: Option<&GoalSnapshot>,
    attempts: Option<&ExternalActions>,
    source_reports: bool,
) {
    let recovery = &mut data["recovery"];
    let mut required = vec!["id", "revision", "passed", "evidence"];
    if args.get("passed").and_then(Value::as_bool) != Some(false) {
        if let Some(assignment) = goal.and_then(|g| g.assignment.as_ref()) {
            recovery["expected_coverage_entries"] =
                json!(assignment.acceptance.constraints.len() + 1);
            required.push("coverage");
        }
        if source_reports {
            required.push("sources");
        }
    }
    required.retain(|key| !args.contains_key(*key));
    recovery["missing_fields"] = json!(required);
    if !source_reports && args.contains_key("sources") {
        recovery["prohibited_fields"] = json!(["sources"]);
    }
    let Ok(actions) = checks(attempts, goal) else {
        return;
    };
    let ids: Vec<_> = args
        .get("check_ids")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .take(16)
        .filter_map(Value::as_i64)
        .collect();
    let selected: Vec<_> = actions
        .iter()
        .rev()
        .filter(|a| ids.contains(&a.number()))
        .collect();
    if eligibility(recovery, goal, &selected).is_ok()
        && let Some(stale) = recovery["stale_check_ids"].as_array_mut()
    {
        stale.extend(
            ids.iter()
                .filter(|id| !selected.iter().any(|a| a.number() == **id))
                .map(|id| json!(id)),
        );
    }
}
