//! Advisory evidence diagnostics. Verification always checks the journal again.
use super::*;

pub(super) fn validate_fresh_project_check(
    journal: &ExternalActions,
    actions: &[ExternalAction],
    action: &ExternalAction,
) -> Result<(), String> {
    let id = action.id;
    let check = action
        .project_check
        .as_ref()
        .ok_or_else(|| format!("ordinary command #{id} is not a project check"))?;
    if actions.iter().any(|later| {
        later.id > id
            && later
                .project_check
                .as_ref()
                .is_some_and(|c| c.name == check.name && c.worker_attempt == check.worker_attempt)
    }) {
        return Err(format!("check #{id} was superseded by a later attempt"));
    }
    action
        .validate_project_check(journal.workspace_root())
        .map_err(|e| e.to_string())
}

pub(super) fn eligibility(
    data: &mut Value,
    journal: Option<&ExternalActions>,
    goal: Option<&GoalSnapshot>,
    actions: &[ExternalAction],
    page: &[&ExternalAction],
) -> Result<(), String> {
    let journal = journal.ok_or("this session has no operation journal")?;
    let goal = goal.ok_or("no active goal")?;
    let mut eligible = vec![];
    let mut stale = vec![];
    for action in page {
        if goal.checks_after.is_some_and(|floor| action.id <= floor)
            || (action.project_check.is_some()
                && validate_fresh_project_check(journal, actions, action).is_err())
        {
            stale.push(action.id);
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
    if goal.assignment.is_some()
        && let Some(latest) = actions.last()
    {
        data["required_latest_check_id"] = json!(latest.id);
    }
    Ok(())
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
    if eligibility(recovery, journal, goal, &actions, &selected).is_ok()
        && let Some(stale) = recovery["stale_check_ids"].as_array_mut()
    {
        stale.extend(
            ids.iter()
                .filter(|id| !selected.iter().any(|a| a.id == **id))
                .map(|id| json!(id)),
        );
    }
}
