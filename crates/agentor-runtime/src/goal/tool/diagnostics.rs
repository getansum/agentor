//! Advisory evidence diagnostics. Verification always checks the journal again.
use super::*;
use std::collections::BTreeMap;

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
            unknown.push(action.id);
        }
        let reason = if action.goal != Some((goal.id, goal.revision)) {
            Some("different_goal_revision")
        } else if goal.checks_after.is_some_and(|floor| action.id <= floor) {
            Some("predates_later_operation")
        } else {
            None
        };
        if let Some(reason) = reason {
            stale.push(action.id);
            stale_reasons.insert(action.id, reason);
        } else if matches!(
            action.status,
            ExternalActionStatus::Exited {
                success: true,
                exit_code: Some(0)
            }
        ) {
            eligible.push(action.id);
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
    journal: Option<&ExternalActions>,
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
    let Ok(actions) = checks(journal, goal) else {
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
        .filter(|a| ids.contains(&a.id))
        .collect();
    if eligibility(recovery, goal, &selected).is_ok()
        && let Some(stale) = recovery["stale_check_ids"].as_array_mut()
    {
        stale.extend(
            ids.iter()
                .filter(|id| !selected.iter().any(|a| a.id == **id))
                .map(|id| json!(id)),
        );
    }
}
