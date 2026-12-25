//! Model-facing operations on the current conversation's goal.

use agentor_core::{
    CriterionProgress, CriterionStatus, Goal, GoalId, GoalRevision, GoalSource, GoalSpec,
    GoalVerification, Session,
};
use agentor_model::{ToolCall, ToolDefinition};
use agentor_tools::{OutputLimits, ReadOptions, Workspace};
use serde::Deserialize;
use serde_json::{Map, Value, json};

use super::{GoalSnapshot, GoalStatus, new_goal};
use crate::session_store::{
    ExternalAction, ExternalActionKind, ExternalActionStatus, ExternalActions,
};

#[cfg(test)]
mod check_tests;

pub(crate) const NAME: &str = "session_goal";
const OUTCOME_CHARS: usize = 512;
const CONSTRAINT_CHARS: usize = 2048;
const MAX_CRITERIA: usize = 16;
const EVIDENCE_CHARS: usize = 4096;
const COVERAGE_CHARS: usize = 512;

mod diagnostics;

/// Overlay a host dependency failure without treating a read as a failed mutation.
pub(crate) fn dependency_blocked(
    data: &mut Value,
    goal: &GoalSnapshot,
    attempts: Option<&ExternalActions>,
    workspace: Option<&Workspace>,
    error: &str,
) {
    if data.get("verification_readiness").is_none() {
        diagnostics::describe(data, Some(goal), attempts, workspace);
    }
    if let Some(actions) = data["allowed_actions"].as_array_mut() {
        actions.retain(|action| action != "complete");
    }
    let readiness = &mut data["verification_readiness"];
    readiness["ready_to_complete"] = json!(false);
    readiness["dependency_error"] = json!(error);
    data["next_step"] = json!(error);
}

pub(crate) fn definition(source_reports: bool) -> ToolDefinition {
    let evidence = if source_reports {
        "A passing report cites sources, not check_ids."
    } else {
        "To cite commands, call checks after the last change and pass only relevant eligible_check_ids."
    };
    let mut tool = ToolDefinition {
        name: NAME.into(),
        description: Some(format!(
            "Keep the one current goal. get: goal, allowed_actions and next_step. checks: its recorded commands, by check_ids or before_check_id. These two and start take no id or revision; every other action requires both. start: outcome + title, only without an active goal. revise: next outcome and/or constraints of the plan; omitted fields stay. progress: criterion_id + status, evidence for verified/failed/blocked. verify: passed + evidence, with coverage on success. complete: after a passing verify; send the final answer next. blocked: evidence. {evidence} Errors name missing fields and the recovery step. Only the operator cancels."
        )),
        parameters: Map::from_iter([
            ("type".into(), json!("object")),
            ("additionalProperties".into(), json!(false)),
            ("required".into(), json!(["action"])),
            (
                "properties".into(),
                json!({
                    "action": {"enum": ["get", "checks", "start", "revise", "progress", "verify", "complete", "continue", "blocked"]},
                    "title": {"type":"string","maxLength":72,"description":"Topic in user's language; no secrets. Manual titles win."},
                    "criterion_id": {"type":"integer", "minimum":1,"description":"One-based, within scope."},
                    "scope": {"enum":["acceptance","plan"],"description":"Original criteria (default) or the revised plan."},
                    "status": {"enum":["pending","in_progress","verified","failed","blocked"]},
                    "id": {"type": "integer", "minimum": 1},
                    "revision": {"type": "integer", "minimum": 1},
                    "outcome": {"type": "string", "minLength":1, "maxLength":OUTCOME_CHARS, "description": "Requested result in user's language."},
                    "check_ids": {"type":"array","maxItems":16,"uniqueItems":true,"items":{"type":"integer","minimum":1}},
                    "check_replacements": {"type":"array","maxItems":16,"description":"Only when a blocker asks for it.","items":{"type":"object","additionalProperties":false,"required":["unknown_id","passed_id","evidence"],"properties":{"unknown_id":{"type":"integer"},"passed_id":{"type":"integer"},"evidence":{"type":"string"}}}},
                    "before_check_id": {"type":"integer","minimum":1},
                    "sources": {"type":"array", "description":"Exact nonblank full lines including indentation; relative path and quote up to 512 bytes each.", "minItems":1, "maxItems":8, "uniqueItems":true, "items":{
                        "type":"object", "additionalProperties":false, "required":["path","line","quote"],
                        "properties":{
                            "path":{"type":"string","maxLength":512},
                            "line":{"type":"integer","minimum":1},
                            "quote":{"type":"string","maxLength":512}
                        }
                    }},
                    "passed": {"type": "boolean"},
                    "evidence": {"type": "string", "maxLength": EVIDENCE_CHARS, "description":format!("Progress: max {COVERAGE_CHARS} characters.")},
                    "coverage": {"type": "array", "description":"Observations in original order, outcome first.", "maxItems": MAX_CRITERIA + 1, "items": {"type": "string", "maxLength": COVERAGE_CHARS}},
                    "constraints": {"type": "array", "maxItems": MAX_CRITERIA, "description":format!("User requirements only; {CONSTRAINT_CHARS} characters total."),"items": {"type": "string", "minLength":1, "maxLength":CONSTRAINT_CHARS}}
                }),
            ),
        ]),
    };
    if !source_reports && let Some(props) = tool.parameters["properties"].as_object_mut() {
        props.remove("sources");
    }
    tool
}

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
enum Request {
    Get {},
    Checks {
        before_check_id: Option<i64>,
        #[serde(default)]
        check_ids: Vec<i64>,
    },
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
        outcome: Option<String>,
        constraints: Option<Vec<String>>,
    },
    Progress {
        id: GoalId,
        revision: GoalRevision,
        criterion_id: usize,
        status: CriterionStatus,
        scope: Option<ProgressScope>,
        #[serde(default)]
        evidence: String,
        #[serde(default)]
        check_ids: Vec<i64>,
        #[serde(default)]
        sources: Vec<GoalSource>,
    },
    Verify {
        id: GoalId,
        revision: GoalRevision,
        passed: bool,
        evidence: String,
        #[serde(default)]
        coverage: Vec<String>,
        #[serde(default)]
        check_replacements: Vec<agentor_core::CheckReplacement>,
        #[serde(default)]
        check_ids: Vec<i64>,
        #[serde(default)]
        sources: Vec<GoalSource>,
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

/// Fields that refer to an existing goal.
const OTHER_ACTION_FIELDS: &[&str] = &[
    "id",
    "revision",
    "criterion_id",
    "scope",
    "status",
    "check_ids",
    "check_replacements",
    "before_check_id",
];

#[derive(Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
enum ProgressScope {
    Acceptance,
    Plan,
}

fn progress_scope(
    requested: Option<ProgressScope>,
    snapshot: &GoalSnapshot,
    criterion_id: usize,
) -> ProgressScope {
    requested.unwrap_or_else(|| {
        if snapshot.acceptance().constraints.is_empty()
            && (1..=snapshot.spec.constraints.len()).contains(&criterion_id)
        {
            ProgressScope::Plan
        } else {
            ProgressScope::Acceptance
        }
    })
}

/// Returns the current state even after an error, so a stale call can recover.
pub(crate) fn invoke(
    session: &mut Session,
    call: &ToolCall,
    attempts: Option<&ExternalActions>,
    report_workspace: Option<&Workspace>,
    persist: impl FnOnce(&GoalSnapshot) -> Result<(), String>,
) -> (Value, Option<GoalSnapshot>) {
    let before = session.goal().map(Goal::snapshot);
    let failure = |code: &str, error: String, hint: &str| {
        let mut data = json!({"goal":before,"error":error,"code":code,"recovery":{"hint":hint}});
        if code != "goal_persist" {
            diagnostics::describe(&mut data, before.as_ref(), attempts, report_workspace);
            match call.arguments.get("action").and_then(Value::as_str) {
                Some("verify") => diagnostics::verify(
                    &mut data,
                    &call.arguments,
                    before.as_ref(),
                    attempts,
                    report_workspace.is_some(),
                ),
                Some("progress") => diagnostics::progress(&mut data, before.as_ref()),
                _ => {}
            }
        }
        (data, None)
    };
    // Optional display metadata is not part of the goal or its revision.
    let mut arguments = call.arguments.clone();
    arguments.remove("title");
    // A new goal has no state yet that the fields of other actions could refer to.
    let mut ignored: Vec<&str> = Vec::new();
    if arguments.get("action").and_then(Value::as_str) == Some("start") {
        ignored.extend(OTHER_ACTION_FIELDS);
        ignored.retain(|field| arguments.remove(*field).is_some());
    }
    if let Some(next_call) = diagnostics::goal_read_retry(&arguments) {
        let (mut data, _) = failure(
            "invalid_arguments",
            "get and checks use the current goal and do not accept id or revision".into(),
            "Retry without id or revision; the call will use the current goal.",
        );
        data["recovery"]["next_call"] = next_call;
        return (data, None);
    }
    let request = match serde_json::from_value::<Request>(Value::Object(arguments)) {
        Ok(request) => request,
        Err(error) => {
            return failure(
                "invalid_arguments",
                error.to_string(),
                "Supply the required fields for this action.",
            );
        }
    };
    if report_workspace.is_none() && call.arguments.contains_key("sources") {
        return failure(
            "sources_unavailable",
            "only read-only workers can verify with sources".into(),
            "Remove sources; use checks for recorded evidence.",
        );
    }
    if let Request::Checks {
        before_check_id,
        check_ids,
    } = &request
    {
        if let Err(error) = distinct_ids(check_ids) {
            return failure(
                "invalid_arguments",
                error,
                "Use at most 16 distinct positive check_ids.",
            );
        }
        if before_check_id.is_some_and(|id| id <= 0) {
            return failure(
                "invalid_arguments",
                "before_check_id must be positive".into(),
                "Use next_before_check_id from checks.",
            );
        }
        let result = check_history(attempts, before.as_ref()).and_then(|actions| {
            let (page, next) = check_page(&actions, *before_check_id, check_ids);
            let mut data = json!({"goal":before, "checks":page, "next_before_check_id":next});
            diagnostics::eligibility(&mut data, before.as_ref(), &page)?;
            diagnostics::describe(&mut data, before.as_ref(), attempts, report_workspace);
            Ok(data)
        });
        return match result {
            Ok(data) => (data, None),
            Err(error) => failure(
                "checks_unavailable",
                error,
                "Check for an active goal and recorded operations.",
            ),
        };
    }
    let get = matches!(request, Request::Get {});
    let start = matches!(request, Request::Start { .. });
    let completing = matches!(request, Request::Complete { .. });
    let partial_revision = matches!(
        &request,
        Request::Revise {
            outcome,
            constraints,
            ..
        } if outcome.is_some() != constraints.is_some()
    );
    let scope = match &request {
        Request::Progress {
            criterion_id,
            scope,
            ..
        } => before.as_ref().map(|snapshot| {
            (
                progress_scope(*scope, snapshot, *criterion_id),
                scope.is_none(),
            )
        }),
        _ => None,
    };
    let mut goal = match apply(before.as_ref(), request, attempts, report_workspace) {
        Ok(Some(goal)) => goal,
        Ok(None) => {
            let mut result = json!({"goal":before});
            diagnostics::describe(&mut result, before.as_ref(), attempts, report_workspace);
            if get
                && attempts.is_some()
                && before
                    .as_ref()
                    .is_some_and(|g| g.status == GoalStatus::Active)
            {
                diagnostics::recent_checks(&mut result, before.as_ref(), attempts);
            }
            if completing {
                result["next_step"] = json!("Send the final answer now for the turn-end check.");
                result["completion"] = json!({
                    "status":"requested",
                    "hint":"Send your final answer now. The goal stays active until the final check. If more work remains, revise this goal instead of starting another."
                });
            }
            if partial_revision {
                result["argument_adjustments"] =
                    json!(["Preserved the omitted field of the current working goal."]);
            }
            return (result, None);
        }
        Err(error) => {
            if start && let Some(goal) = before.as_ref().filter(|g| g.status == GoalStatus::Active)
            {
                let (mut data, _) = failure(
                    "goal_rejected",
                    error,
                    "For the next step of this assignment, use revise. Original acceptance stays unchanged.",
                );
                let mut args = call.arguments.clone();
                args.retain(|field, _| !ignored.contains(&field.as_str()));
                args.insert("action".into(), json!("revise"));
                args.insert("id".into(), json!(goal.id));
                args.insert("revision".into(), json!(goal.revision));
                data["recovery"]["next_call"] = json!({"name":NAME,"arguments":args});
                return (data, None);
            }
            return failure(
                "goal_rejected",
                error,
                "Review the current goal, revision and evidence before retrying.",
            );
        }
    };
    if start && let Some(message) = session.current_user_request() {
        goal.bind_assignment(message.to_owned());
    }
    let snapshot = goal.snapshot();
    if let Err(error) = persist(&snapshot) {
        return failure(
            "goal_persist",
            error,
            "Resolve the storage failure first; no goal changes were published.",
        );
    }
    session.set_goal(goal);
    let mut result = json!({"goal":snapshot});
    diagnostics::describe(&mut result, Some(&snapshot), attempts, report_workspace);
    if partial_revision {
        result["argument_adjustments"] =
            json!(["Preserved the omitted field of the current working goal."]);
    }
    if !ignored.is_empty() {
        let fields = ignored.join(", ");
        result["argument_adjustments"] =
            json!([format!("Ignored fields that start does not use: {fields}.")]);
    }
    if let Some((scope, inferred)) = scope {
        result["progress_scope"] = json!(match scope {
            ProgressScope::Acceptance => "acceptance",
            ProgressScope::Plan => "plan",
        });
        if inferred && scope == ProgressScope::Plan {
            result["argument_adjustments"] = json!([
                "Selected working-plan progress because original acceptance has no criteria."
            ]);
        }
    }
    (result, Some(snapshot))
}

fn apply(
    previous: Option<&GoalSnapshot>,
    request: Request,
    attempts: Option<&ExternalActions>,
    report_workspace: Option<&Workspace>,
) -> Result<Option<Goal>, String> {
    match request {
        Request::Get {} | Request::Checks { .. } => Ok(None),
        Request::Blocked {
            id,
            revision,
            evidence,
        } => {
            require_active(previous, id, revision)?;
            validate_length(
                "blocker evidence",
                evidence.trim().chars().count(),
                EVIDENCE_CHARS,
            )?;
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
                return Err("an active goal already exists; use revise for the next step".into());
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
            if outcome.is_none() && constraints.is_none() {
                return Err("revise requires outcome or constraints".into());
            }
            let outcome = outcome.unwrap_or_else(|| goal.spec().outcome.clone());
            let constraints = constraints.unwrap_or_else(|| goal.spec().constraints.clone());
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
        Request::Progress {
            id,
            revision,
            criterion_id,
            status,
            scope,
            evidence,
            check_ids,
            sources,
        } => {
            let snapshot = require_active(previous, id, revision)?;
            let evidence = evidence.trim().to_owned();
            if !evidence.is_empty() {
                validate_length(
                    "criterion evidence",
                    evidence.chars().count(),
                    COVERAGE_CHARS,
                )?;
            }
            let verified = status == CriterionStatus::Verified;
            if !verified
                && status != CriterionStatus::Failed
                && (!check_ids.is_empty() || !sources.is_empty())
            {
                return Err("only verified or failed criteria accept checks".into());
            }
            if verified || status == CriterionStatus::Failed {
                distinct_ids(&check_ids)?;
                validate_verification(
                    attempts,
                    report_workspace,
                    snapshot,
                    &GoalVerification {
                        passed: verified,
                        evidence: evidence.clone(),
                        coverage: vec![],
                        check_ids: check_ids.clone(),
                        check_replacements: vec![],
                        sources: sources.clone(),
                    },
                )?;
            }
            let mut goal = current(previous, id)?;
            let item = CriterionProgress {
                criterion_id,
                status,
                evidence,
                check_ids,
                sources,
            };
            match progress_scope(scope, snapshot, criterion_id) {
                ProgressScope::Acceptance => goal.record_progress(revision, item),
                ProgressScope::Plan => goal.record_plan_progress(revision, item),
            }
            .map_err(|err| err.to_string())?;
            Ok(Some(goal))
        }
        Request::Verify {
            id,
            revision,
            passed,
            evidence,
            coverage,
            check_replacements,
            check_ids,
            sources,
        } => {
            let snapshot = require_active(previous, id, revision)?;
            let evidence = evidence.trim();
            validate_length(
                "verification evidence",
                evidence.chars().count(),
                EVIDENCE_CHARS,
            )?;
            if coverage.len() > MAX_CRITERIA + 1 {
                return Err(format!(
                    "coverage: {} entries; provide one for the outcome and one per original criterion (at most {} total)",
                    coverage.len(),
                    MAX_CRITERIA + 1
                ));
            }
            for text in &coverage {
                validate_length(
                    "coverage entry",
                    text.trim().chars().count(),
                    COVERAGE_CHARS,
                )?;
            }
            distinct_ids(&check_ids)?;
            if passed
                && let Some(assignment) = &snapshot.assignment
                && coverage.len() != 1 + assignment.acceptance.constraints.len()
            {
                return Err("passing verification requires coverage of the original outcome and every fixed acceptance criterion".into());
            }
            let verification = GoalVerification {
                passed,
                evidence: evidence.into(),
                coverage,
                check_ids,
                check_replacements,
                sources,
            };
            validate_verification(attempts, report_workspace, snapshot, &verification)?;
            let mut goal = current(previous, id)?;
            goal.verify(revision, verification)
                .map_err(|error| error.to_string())?;
            Ok(Some(goal))
        }
        Request::Complete { id, revision } => {
            let goal = require_active(previous, id, revision)?;
            let Some(verification) = goal.verification.as_ref().filter(|v| v.passed) else {
                return Err(
                    "completion requires passing verification for the current goal revision".into(),
                );
            };
            validate_verification(attempts, report_workspace, goal, verification)?;
            Ok(None) // Only the stop boundary may commit a model completion request.
        }
        Request::Cancel { id, revision } => {
            require_active(previous, id, revision)?;
            Err("only the operator can cancel a goal".into())
        }
    }
}

const CHECK_PAGE_SIZE: usize = 32;

fn check_page<'a>(
    checks: &'a [ExternalAction],
    before: Option<i64>,
    ids: &[i64],
) -> (Vec<&'a ExternalAction>, Option<i64>) {
    let mut filtered = checks.iter().rev().filter(|action| {
        before.is_none_or(|before| action.number() < before)
            && (ids.is_empty() || ids.contains(&action.number()))
    });
    let page: Vec<_> = filtered.by_ref().take(CHECK_PAGE_SIZE).collect();
    let next = filtered
        .next()
        .and_then(|_| page.last().map(|action| action.number()));
    (page, next)
}

fn checks(
    attempts: Option<&ExternalActions>,
    goal: Option<&GoalSnapshot>,
) -> Result<Vec<ExternalAction>, String> {
    let mut actions = check_history(attempts, goal)?;
    actions.retain(|action| action.goal == goal.map(|goal| (goal.id, goal.revision)));
    Ok(actions)
}

fn check_history(
    attempts: Option<&ExternalActions>,
    goal: Option<&GoalSnapshot>,
) -> Result<Vec<ExternalAction>, String> {
    let goal = goal
        .filter(|goal| goal.status == GoalStatus::Active)
        .ok_or("no active goal")?;
    let attempts = attempts.ok_or("this session records no operations")?;
    let mut actions = attempts.actions().map_err(|error| error.to_string())?;
    actions.retain(|action| {
        action.goal.is_some_and(|(id, revision)| {
            id == goal.id
                && (revision == goal.revision
                    || (revision.0 < goal.revision.0
                        && action.status == ExternalActionStatus::OutcomeUnknown))
        }) && matches!(
            action.kind,
            ExternalActionKind::Exec | ExternalActionKind::Shell
        )
    });
    Ok(actions)
}

pub(super) fn validate_verification(
    attempts: Option<&ExternalActions>,
    report_workspace: Option<&Workspace>,
    goal: &GoalSnapshot,
    verification: &GoalVerification,
) -> Result<(), String> {
    validate_replacements(attempts, goal, verification)?;
    let sources = &verification.sources;
    if sources.is_empty() {
        if report_workspace.is_some() && verification.passed {
            return Err("read-only workers must provide sources with the report".into());
        }
        return validate_checks(
            attempts,
            Some(goal),
            &verification.check_ids,
            verification.passed,
        );
    }
    let workspace = report_workspace.ok_or("only read-only workers can verify with sources")?;
    if !verification.check_ids.is_empty()
        || verification.evidence.trim().is_empty()
        || sources.len() > 8
        || sources
            .iter()
            .enumerate()
            .any(|(i, s)| sources[..i].contains(s))
    {
        return Err("provide a report and 1–8 distinct sources without check_ids".into());
    }
    if attempts.is_some() && !checks(attempts, Some(goal))?.is_empty() {
        return Err("source reports cannot replace recorded command checks".into());
    }
    for source in sources {
        if source.path.len() > 512
            || std::path::Path::new(&source.path).is_absolute()
            || source.line == 0
            || source.quote.trim().is_empty()
            || source.quote.len() > 512
        {
            return Err(
                "cite a relative path, positive line and exact nonblank quote (512 bytes each)"
                    .into(),
            );
        }
        let options = ReadOptions {
            start_line: Some(source.line),
            end_line: Some(source.line),
            limits: OutputLimits {
                max_items: 1,
                max_bytes: 512,
            },
            ..ReadOptions::default()
        };
        if !workspace.read(&source.path, options).is_ok_and(|result| {
            result
                .lines
                .first()
                .is_some_and(|line| !line.truncated && line.text == source.quote)
        }) {
            return Err(format!(
                "source does not match {}:{}; read the current file",
                source.path, source.line
            ));
        }
    }
    Ok(())
}

/// Replacements affect this verification only; they never attest to the old exit.
fn validate_replacements(
    attempts: Option<&ExternalActions>,
    goal: &GoalSnapshot,
    verification: &GoalVerification,
) -> Result<(), String> {
    let replacements = &verification.check_replacements;
    if replacements.is_empty() {
        return Ok(());
    }
    if !verification.passed || !verification.sources.is_empty() {
        return Err("check replacements require passing command verification".into());
    }
    distinct_ids(&verification.check_ids)?;
    distinct_ids(
        &replacements
            .iter()
            .map(|r| r.unknown_id)
            .collect::<Vec<_>>(),
    )?;
    let attempts = attempts.ok_or("this session records no operations")?;
    let actions = attempts.actions().map_err(|error| error.to_string())?;
    for replacement in replacements {
        let old_id = replacement.unknown_id;
        let new_id = replacement.passed_id;
        let evidence = replacement.evidence.trim();
        if evidence.is_empty() || evidence.chars().count() > COVERAGE_CHARS {
            return Err(format!(
                "check #{old_id}: explain why the stopped check was safe to repeat and how the rerun verifies the same result"
            ));
        }
        let old = actions
            .iter()
            .find(|action| {
                action.number() == old_id
                    && action.goal.is_some_and(|(id, revision)| {
                        id == goal.id && revision.0 <= goal.revision.0
                    })
                    && action.status == ExternalActionStatus::OutcomeUnknown
                    && matches!(
                        action.kind,
                        ExternalActionKind::Exec | ExternalActionKind::Shell
                    )
            })
            .ok_or_else(|| {
                format!("check #{old_id} is not an unknown command attempt of this goal")
            })?;
        if new_id <= old_id || !verification.check_ids.contains(&new_id) {
            return Err(format!(
                "check #{old_id}: cite a later passing check in check_ids"
            ));
        }
        // Full exit and freshness checks are applied by validate_checks below.
        if !actions
            .iter()
            .any(|new| new.number() == new_id && new.executor == old.executor)
        {
            return Err(format!(
                "check #{new_id} must have the same executor as #{old_id}"
            ));
        }
    }
    Ok(())
}

fn distinct_ids(ids: &[i64]) -> Result<(), String> {
    let unique: std::collections::BTreeSet<_> = ids.iter().copied().collect();
    if ids.len() > 16 || unique.len() != ids.len() || ids.iter().any(|&id| id <= 0) {
        return Err("provide at most 16 distinct positive check IDs per evidence group".into());
    }
    Ok(())
}

fn validate_checks(
    attempts: Option<&ExternalActions>,
    goal: Option<&GoalSnapshot>,
    ids: &[i64],
    passed: bool,
) -> Result<(), String> {
    if ids.is_empty() {
        return Ok(());
    }
    let actions = checks(attempts, goal)?;
    let mut all_passed = true;
    for id in ids {
        let action = actions
            .iter()
            .find(|action| action.number() == *id)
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
    Ok(())
}

fn require_active(
    previous: Option<&GoalSnapshot>,
    id: GoalId,
    revision: GoalRevision,
) -> Result<&GoalSnapshot, String> {
    let goal = previous
        .filter(|goal| goal.id == id)
        .ok_or("goal ID does not match the current goal")?;
    if goal.revision != revision {
        return Err(agentor_core::GoalError::StaleRevision {
            expected: revision,
            actual: goal.revision,
        }
        .to_string());
    }
    if goal.status != GoalStatus::Active {
        return Err("not the current active goal revision".into());
    }
    Ok(goal)
}

fn current(previous: Option<&GoalSnapshot>, id: GoalId) -> Result<Goal, String> {
    let snapshot = previous
        .filter(|goal| goal.id == id)
        .ok_or("goal ID does not match the current goal")?;
    Goal::from_snapshot(snapshot.clone()).map_err(|error| error.to_string())
}

fn validate_length(field: &str, actual: usize, limit: usize) -> Result<(), String> {
    if actual == 0 {
        return Err(format!("{field} must be nonempty"));
    }
    if actual > limit {
        return Err(format!(
            "{field}: {actual}/{limit} characters; shorten by at least {} characters",
            actual - limit
        ));
    }
    Ok(())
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
    validate_length("outcome", outcome.chars().count(), OUTCOME_CHARS)?;
    if constraints.len() > MAX_CRITERIA {
        return Err(format!(
            "constraints: {}/{MAX_CRITERIA} entries; group related requirements without dropping any",
            constraints.len()
        ));
    }
    if !constraints.is_empty() {
        validate_length(
            "constraints combined",
            constraints.iter().map(|s| s.chars().count()).sum(),
            CONSTRAINT_CHARS,
        )?;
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
    fn revise_preserves_omitted_fields_and_original_acceptance() {
        fn run(session: &mut Session, args: Value) -> Value {
            invoke(
                session,
                &ToolCall {
                    id: "revise".into(),
                    name: NAME.into(),
                    arguments: args.as_object().unwrap().clone(),
                },
                None,
                None,
                |_| Ok(()),
            )
            .0
        }

        let mut goal = Goal::new(
            GoalId(1),
            GoalSpec {
                outcome: "Original".into(),
                constraints: vec!["Original criterion".into()],
            },
        );
        goal.bind_assignment("Original request".into());
        let mut session = Session::new(String::new(), String::new(), vec![]);
        let empty = run(&mut session, json!({"action":"get"}));
        assert_eq!(empty["allowed_actions"], json!(["get", "start"]));
        let started = run(
            &mut Session::new(String::new(), String::new(), vec![]),
            json!({"action":"start","title":"T","outcome":"New","criterion_id":1}),
        );
        assert_eq!(started["goal"]["spec"]["outcome"], "New");
        assert!(
            started["argument_adjustments"][0]
                .as_str()
                .unwrap()
                .contains("criterion_id")
        );
        session.set_goal(goal);

        let result = run(
            &mut session,
            json!({"action":"revise","id":1,"revision":1,"constraints":["Working criterion"]}),
        );
        assert_eq!(result["goal"]["spec"]["outcome"], "Original");
        assert!(result["argument_adjustments"].is_array());
        let result = run(
            &mut session,
            json!({"action":"revise","id":1,"revision":2,"outcome":"Updated"}),
        );
        assert_eq!(
            result["goal"]["spec"]["constraints"],
            json!(["Working criterion"])
        );
        let snapshot = session.goal().unwrap().snapshot();
        assert_eq!(snapshot.acceptance().outcome, "Original");
        assert_eq!(snapshot.acceptance().constraints, ["Original criterion"]);

        for args in [
            json!({"action":"revise","id":1,"revision":2,"constraints":[]}),
            json!({"action":"revise","id":1,"revision":3}),
            json!({"action":"revise","id":1,"revision":3,"outcome":""}),
            json!({"action":"start","constraints":[]}),
        ] {
            assert!(run(&mut session, args)["error"].is_string());
        }
        let result = run(
            &mut session,
            json!({"action":"revise","id":1,"revision":3,"constraints":[]}),
        );
        assert_eq!(result["goal"]["spec"]["outcome"], "Updated");
        assert_eq!(result["goal"]["spec"]["constraints"], json!([]));
        assert_eq!(
            result["verification_readiness"]["expected_coverage_entries"],
            2
        );
        assert_eq!(
            result["verification_readiness"]["passing_verify_requires"],
            json!(["id", "revision", "passed", "evidence", "coverage"])
        );
        assert_eq!(
            session.goal().unwrap().snapshot().acceptance().constraints,
            ["Original criterion"]
        );
    }

    #[test]
    fn progress_for_revised_plan_is_separate_from_original_acceptance() {
        let mut goal = Goal::new(
            GoalId(1),
            GoalSpec {
                outcome: "Original task".into(),
                constraints: vec![],
            },
        );
        goal.bind_assignment("Original request".into());
        goal.replace_spec(
            GoalRevision(1),
            GoalSpec {
                outcome: "Working plan".into(),
                constraints: (1..=5).map(|id| format!("Task {id}")).collect(),
            },
        )
        .unwrap();
        let mut session = Session::new(String::new(), String::new(), vec![]);
        session.set_goal(goal);
        for id in 1..=5 {
            let args = json!({"action":"progress","id":1,"revision":2,
                "criterion_id":id,"status":"in_progress"});
            let (result, _) = invoke(
                &mut session,
                &ToolCall {
                    id: format!("progress-{id}"),
                    name: NAME.into(),
                    arguments: args.as_object().unwrap().clone(),
                },
                None,
                None,
                |_| Ok(()),
            );
            assert_eq!(result["progress_scope"], "plan");
            assert!(result["argument_adjustments"].is_array());
        }
        let snapshot = session.goal().unwrap().snapshot();
        assert!(snapshot.acceptance().constraints.is_empty());
        assert!(snapshot.progress.is_empty());
        assert_eq!(snapshot.plan_progress.len(), 5);
        let restored: GoalSnapshot =
            serde_json::from_slice(&serde_json::to_vec(&snapshot).unwrap()).unwrap();
        let mut goal = Goal::from_snapshot(restored).unwrap();
        assert!(
            apply(
                Some(&goal.snapshot()),
                serde_json::from_value(json!({"action":"complete","id":1,"revision":2})).unwrap(),
                None,
                None,
            )
            .is_err()
        );
        assert!(
            apply(
                Some(&goal.snapshot()),
                serde_json::from_value(json!({"action":"progress","id":1,"revision":2,
                "criterion_id":1,"status":"verified","scope":"plan"}))
                .unwrap(),
                None,
                None,
            )
            .is_err()
        );
        let mut invalid = goal.snapshot();
        invalid.plan_progress[0].criterion_id = 6;
        assert!(Goal::from_snapshot(invalid).is_err());
        goal.replace_spec(
            GoalRevision(2),
            GoalSpec {
                outcome: "Revised again".into(),
                constraints: vec!["New task".into()],
            },
        )
        .unwrap();
        assert!(goal.snapshot().plan_progress.is_empty());
    }

    #[test]
    fn explicit_plan_scope_does_not_change_original_acceptance_progress() {
        let mut goal = Goal::new(
            GoalId(1),
            GoalSpec {
                outcome: "Original".into(),
                constraints: vec!["Original criterion".into()],
            },
        );
        goal.bind_assignment("Request".into());
        goal.replace_spec(
            GoalRevision(1),
            GoalSpec {
                outcome: "Working plan".into(),
                constraints: vec!["Plan criterion".into()],
            },
        )
        .unwrap();
        let update = |scope: &str| {
            serde_json::from_value(json!({"action":"progress","id":1,"revision":2,
                "criterion_id":1,"status":"verified","scope":scope,"evidence":"checked"}))
            .unwrap()
        };
        let goal = apply(Some(&goal.snapshot()), update("plan"), None, None)
            .unwrap()
            .unwrap();
        assert!(goal.snapshot().progress.is_empty());
        assert_eq!(goal.snapshot().plan_progress.len(), 1);
        assert_eq!(
            goal.snapshot().criteria().next().unwrap().1,
            CriterionStatus::Pending
        );
        let mut goal = apply(Some(&goal.snapshot()), update("acceptance"), None, None)
            .unwrap()
            .unwrap();
        assert_eq!(goal.snapshot().progress.len(), 1);
        goal.invalidate_checks(None);
        assert!(goal.snapshot().progress.is_empty());
        assert!(goal.snapshot().plan_progress.is_empty());
    }

    #[test]
    fn criterion_progress_is_revision_scoped_and_never_completes_the_goal() {
        let mut goal = Goal::new(
            GoalId(1),
            GoalSpec {
                outcome: "Ship".into(),
                constraints: vec!["Build".into(), "Test".into()],
            },
        );
        goal.bind_assignment("Ship".into());
        let update = |goal: &Goal, args| {
            apply(
                Some(&goal.snapshot()),
                serde_json::from_value(args).unwrap(),
                None,
                None,
            )
        };
        let progress = |id, status: &str, evidence: &str| json!({"action":"progress", "id":1,"revision":1,"criterion_id":id,"status":status,"evidence":evidence});
        assert!(update(&goal, progress(0, "in_progress", "")).is_err());
        assert!(update(&goal, progress(3, "verified", "ok")).is_err());
        assert!(update(&goal, progress(1, "verified", " ")).is_err());
        let goal = update(&goal, progress(1, "verified", "build ok"))
            .unwrap()
            .unwrap();
        let goal = update(&goal, progress(2, "failed", "one failure"))
            .unwrap()
            .unwrap();
        let saved = serde_json::to_vec(&goal.snapshot()).unwrap();
        let mut restored = Goal::from_snapshot(serde_json::from_slice(&saved).unwrap()).unwrap();
        let snapshot = restored.snapshot();
        assert_eq!(
            snapshot.criteria().collect::<Vec<_>>(),
            [
                ("Build", CriterionStatus::Verified, "build ok"),
                ("Test", CriterionStatus::Failed, "one failure")
            ]
        );
        assert!(update(&restored, json!({"action":"complete", "id":1,"revision":1})).is_err());
        restored.invalidate_checks(None);
        assert_eq!(
            restored.snapshot().criteria().next().unwrap().1,
            CriterionStatus::Pending
        );
        restored
            .replace_spec(
                GoalRevision(1),
                GoalSpec {
                    outcome: "Repair".into(),
                    constraints: vec![],
                },
            )
            .unwrap();
        assert!(update(&restored, progress(2, "verified", "stale")).is_err());
        assert_eq!(restored.snapshot().criteria().count(), 2);
        assert!(restored.snapshot().progress.is_empty());
        let verified = update(&restored, json!({"action":"verify", "id":1,"revision":2,"passed":true,"evidence":"ok","coverage":["shipped","built","tested"]})).unwrap().unwrap();
        assert!(
            verified
                .snapshot()
                .criteria()
                .all(|(_, status, _)| status == CriterionStatus::Verified)
        );
        assert_eq!(verified.status(), GoalStatus::Active);
    }

    #[test]
    fn goal_schema_and_validation_count_characters_not_utf8_bytes() {
        let props = &definition(false).parameters["properties"];
        assert!(props.get("sources").is_none());
        assert!(
            !props["action"]["enum"]
                .as_array()
                .unwrap()
                .contains(&json!("cancel"))
        );
        // Loaded with every request. Protocol details belong in results and errors.
        for (tool, limit) in [(definition(false), 2_500), (definition(true), 2_900)] {
            let size = tool.description.unwrap_or_default().len()
                + json!(tool.parameters).to_string().len();
            assert!(size < limit, "{size}");
        }
        assert!(definition(true).parameters["properties"]["sources"].is_object());
        let outcome = "Я".repeat(props["outcome"]["maxLength"].as_u64().unwrap() as usize);
        let constraints = vec!["Ж".repeat(128); 16];
        assert!(
            props["constraints"]["description"]
                .as_str()
                .unwrap()
                .contains("2048")
        );
        let accepted = spec(outcome.clone(), constraints.clone()).unwrap();
        assert_eq!(accepted.constraints, constraints);
        assert!(
            spec(format!("{outcome}🚀"), vec![])
                .unwrap_err()
                .contains("513/512")
        );
        let mut large = constraints;
        large.push("ещё".into());
        assert!(
            spec(outcome.clone(), large.clone())
                .unwrap_err()
                .contains("17/16")
        );
        large.pop();
        large[0].push_str("ещё");
        assert!(spec(outcome, large).unwrap_err().contains("2051/2048"));
    }

    #[test]
    fn recorded_report_requires_worker_and_live_sources_through_stop() {
        let dir = tempfile::tempdir().unwrap();
        let scope = ExternalActions::new(
            crate::application::session_tape(
                agentor_storage::EnvironmentRoot::at(dir.path().join("environment")),
                &agentor_storage::SessionId::new("worker").unwrap(),
                dir.path(),
            )
            .unwrap(),
        );
        let workspace = Workspace::new(dir.path()).unwrap();
        let file = dir.path().join("guide.md");
        std::fs::write(&file, "# Guide\r\nRun cargo test\r\n").unwrap();
        let mut goal = new_goal(
            None,
            GoalSpec {
                outcome: "Review test instructions".into(),
                constraints: vec![],
            },
        )
        .unwrap();
        goal.bind_assignment("What runs tests?".into());
        let before = goal.snapshot();
        let request = json!({"action":"verify","id":1,"revision":1,"passed":true,
            "evidence":"The guide recommends cargo test.","coverage":["guide.md:2 names the command"],
            "sources":[{"path":"guide.md","line":2,"quote":"Run cargo test"}]});
        let verify = |value, worker| {
            apply(
                Some(&before),
                serde_json::from_value(value).unwrap(),
                Some(&scope),
                worker,
            )
        };
        assert!(verify(request.clone(), None).is_err());
        for sources in [
            json!([]),
            json!([{"path":"../guide.md","line":2,"quote":"Run cargo test"}]),
            json!([{"path":"guide.md","line":2,"quote":"cargo test"}]),
        ] {
            let mut invalid = request.clone();
            invalid["sources"] = sources;
            assert!(verify(invalid, Some(&workspace)).is_err());
        }
        let verified = verify(request, Some(&workspace))
            .unwrap()
            .unwrap()
            .snapshot();
        let saved = serde_json::from_value(serde_json::to_value(verified).unwrap()).unwrap();
        let complete = || {
            apply(
                Some(&saved),
                Request::Complete {
                    id: GoalId(1),
                    revision: GoalRevision(1),
                },
                Some(&scope),
                Some(&workspace),
            )
        };
        let stop = |worker| super::super::gate::eligible(&saved, Some(&scope), worker);
        assert!(complete().is_ok());
        assert!(stop(Some(&workspace)).is_ok());
        assert!(stop(None).is_err());
        let describe = || {
            let mut data = json!({});
            diagnostics::describe(&mut data, Some(&saved), Some(&scope), Some(&workspace));
            data
        };
        let mut state = describe();
        assert_eq!(state["verification_readiness"]["ready_to_complete"], true);
        assert_eq!(
            state["verification_readiness"]["passing_verify_requires"],
            json!([
                "id", "revision", "passed", "evidence", "coverage", "sources"
            ])
        );
        dependency_blocked(
            &mut state,
            &saved,
            Some(&scope),
            Some(&workspace),
            "review findings",
        );
        assert_eq!(state["verification_readiness"]["ready_to_complete"], false);
        assert_eq!(state["next_step"], "review findings");
        std::fs::write(file, "# Guide\nRun cargo check").unwrap();
        assert!(complete().is_err());
        assert!(stop(Some(&workspace)).is_err());
        assert_eq!(
            describe()["verification_readiness"]["ready_to_complete"],
            false
        );
    }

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
        let (data, changed) = invoke(&mut session, &call, None, None, |_| {
            Err("save conflict".into())
        });
        assert_eq!(data["error"], "save conflict");
        assert_eq!(data["code"], "goal_persist");
        assert!(data["goal"].is_null());
        assert!(changed.is_none());
        assert!(session.goal().is_none());

        let (_, changed) = invoke(&mut session, &call, None, None, |_| Ok(()));
        assert_eq!(changed.unwrap().id, GoalId(1));
    }
}
