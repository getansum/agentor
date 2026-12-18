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
use crate::journal::{ExternalAction, ExternalActionKind, ExternalActionStatus, ExternalActions};

#[cfg(test)]
mod check_tests;

pub(crate) const NAME: &str = "session_goal";
const OUTCOME_CHARS: usize = 512;
const CONSTRAINT_CHARS: usize = 2048;
const MAX_CRITERIA: usize = 16;
const EVIDENCE_CHARS: usize = 4096;
const COVERAGE_CHARS: usize = 512;

mod diagnostics;
use diagnostics::validate_fresh_project_check;

pub(crate) fn definition(source_reports: bool) -> ToolDefinition {
    let evidence = if source_reports {
        "Passing reports require sources instead of check_ids."
    } else {
        "verify automatically uses the latest journal command if check_ids are omitted. Use checks to inspect results."
    };
    let mut tool = ToolDefinition {
        name: NAME.into(),
        description: Some(format!(
            "get/checks: no required arguments; start: outcome. Other actions need id + revision. revise: outcome + constraints (plan only); progress: criterion_id + status, explain verified/failed/blocked in evidence; verify: passed + evidence, on success include coverage; blocked: evidence; continue/complete: no extras. Verify before complete. {evidence} Only the operator cancels."
        )),
        parameters: Map::from_iter([
            ("type".into(), json!("object")),
            ("additionalProperties".into(), json!(false)),
            ("required".into(), json!(["action"])),
            (
                "properties".into(),
                json!({
                    "action": {"enum": ["get", "checks", "start", "revise", "progress", "verify", "complete", "continue", "blocked"]},
                    "criterion_id": {"type":"integer", "minimum":1,"description":"One-based original constraint index."},
                    "status": {"enum":["pending","in_progress","verified","failed","blocked"]},
                    "id": {"type": "integer", "minimum": 1},
                    "revision": {"type": "integer", "minimum": 1},
                    "outcome": {"type": "string", "minLength":1, "maxLength":OUTCOME_CHARS, "description": format!("Requested result in the user's language, up to {OUTCOME_CHARS} characters.")},
                    "check_ids": {"type":"array","maxItems":16,"uniqueItems":true,"items":{"type":"integer","minimum":1},"description":"Evidence IDs, or exact lookups with checks. Verify also uses IDs from verified criterion progress."},
                    "before_check_id": {"type":"integer","minimum":1},
                    "check_name": {"type":"string"},
                    "check_criterion": {"type":"integer","minimum":0,"description":"0 is the outcome."},
                    "sources": {"type":"array", "description":"Exact nonblank full lines including indentation; relative path and quote up to 512 bytes each.", "minItems":1, "maxItems":8, "uniqueItems":true, "items":{
                        "type":"object", "additionalProperties":false, "required":["path","line","quote"],
                        "properties":{
                            "path":{"type":"string","maxLength":512},
                            "line":{"type":"integer","minimum":1},
                            "quote":{"type":"string","maxLength":512}
                        }
                    }},
                    "passed": {"type": "boolean"},
                    "evidence": {"type": "string", "maxLength": EVIDENCE_CHARS, "description":format!("Progress: {COVERAGE_CHARS} characters; verify/blocked: {EVIDENCE_CHARS}.")},
                    "coverage": {"type": "array", "description":"One observation per original criterion in order, outcome first.", "maxItems": MAX_CRITERIA + 1, "items": {"type": "string", "maxLength": COVERAGE_CHARS}},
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
        check_name: Option<String>,
        check_criterion: Option<usize>,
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
        outcome: String,
        constraints: Vec<String>,
    },
    Progress {
        id: GoalId,
        revision: GoalRevision,
        criterion_id: usize,
        status: CriterionStatus,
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

/// Returns the current state even after an error, so a stale call can recover.
pub(crate) fn invoke(
    session: &mut Session,
    call: &ToolCall,
    journal: Option<&ExternalActions>,
    report_workspace: Option<&Workspace>,
    persist: impl FnOnce(&GoalSnapshot) -> Result<(), String>,
) -> (Value, Option<GoalSnapshot>) {
    let before = session.goal().map(Goal::snapshot);
    let failure = |code: &str, error: String, hint: &str| {
        let mut data = json!({"goal":before,"error":error,"code":code,"recovery":{"hint":hint}});
        if call.arguments.get("action").and_then(Value::as_str) == Some("verify")
            && code != "goal_persist"
        {
            diagnostics::verify(
                &mut data,
                &call.arguments,
                before.as_ref(),
                journal,
                report_workspace.is_some(),
            );
        }
        (data, None)
    };
    let request = match serde_json::from_value::<Request>(Value::Object(call.arguments.clone())) {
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
            "Remove sources; use checks for journal evidence.",
        );
    }
    if let Request::Checks {
        before_check_id,
        check_name,
        check_criterion,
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
        let result = checks(journal, before.as_ref()).and_then(|actions| {
            let (page, next) = check_page(
                &actions,
                *before_check_id,
                check_name.as_deref(),
                *check_criterion,
                check_ids,
            );
            let mut data = json!({"goal":before, "checks":page, "next_before_check_id":next});
            diagnostics::eligibility(&mut data, journal, before.as_ref(), &actions, &page)?;
            Ok(data)
        });
        return match result {
            Ok(data) => (data, None),
            Err(error) => failure(
                "checks_unavailable",
                error,
                "Check for an active goal and operation journal.",
            ),
        };
    }
    let start = matches!(request, Request::Start { .. });
    let mut goal = match apply(before.as_ref(), request, journal, report_workspace) {
        Ok(Some(goal)) => goal,
        Ok(None) => return (json!({"goal":before}), None),
        Err(error) => {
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
    (json!({"goal":snapshot}), Some(snapshot))
}

fn apply(
    previous: Option<&GoalSnapshot>,
    request: Request,
    journal: Option<&ExternalActions>,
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
                return Err(
                    "an active goal already exists; revise it or request operator cancellation"
                        .into(),
                );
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
        Request::Progress {
            id,
            revision,
            criterion_id,
            status,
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
            if (verified || status == CriterionStatus::Failed)
                && sources.is_empty()
                && (report_workspace.is_none() || !verified)
            {
                validate_checks(
                    journal,
                    Some(snapshot),
                    &check_ids,
                    verified,
                    Some(criterion_id),
                )?;
            } else if verified || status == CriterionStatus::Failed {
                validate_verification(
                    journal,
                    report_workspace,
                    snapshot,
                    &GoalVerification {
                        passed: verified,
                        evidence: evidence.clone(),
                        coverage: vec![],
                        check_ids: check_ids.clone(),
                        sources: sources.clone(),
                    },
                )?;
            }
            let mut goal = current(previous, id)?;
            goal.record_progress(
                revision,
                CriterionProgress {
                    criterion_id,
                    status,
                    evidence,
                    check_ids,
                    sources,
                },
            )
            .map_err(|err| err.to_string())?;
            Ok(Some(goal))
        }
        Request::Verify {
            id,
            revision,
            passed,
            evidence,
            coverage,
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
            let mut verification = GoalVerification {
                passed,
                evidence: evidence.into(),
                coverage,
                check_ids,
                sources,
            };
            if passed && verification.sources.is_empty() {
                if verification.check_ids.is_empty()
                    && journal.is_some()
                    && report_workspace.is_none()
                    && let Some(latest) = checks(journal, Some(snapshot))?.last()
                {
                    verification.check_ids.push(latest.id);
                }
                verification.check_ids.extend(
                    snapshot
                        .progress
                        .iter()
                        .filter(|p| p.status == CriterionStatus::Verified)
                        .flat_map(|p| p.check_ids.iter().copied()),
                );
                verification.check_ids.sort_unstable();
                verification.check_ids.dedup();
            }
            validate_verification(journal, report_workspace, snapshot, &verification)?;
            let mut goal = current(previous, id)?;
            goal.verify(revision, verification)
                .map_err(|error| error.to_string())?;
            Ok(Some(goal))
        }
        Request::Complete { id, revision } => {
            let goal = require_active(previous, id, revision)?;
            let Some(verification) = goal.verification.as_ref().filter(|v| v.passed) else {
                return Err("completion requires passing verification for the current goal revision; fix failed checks before retrying".into());
            };
            validate_verification(journal, report_workspace, goal, verification)?;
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
    name: Option<&str>,
    criterion: Option<usize>,
    ids: &[i64],
) -> (Vec<&'a ExternalAction>, Option<i64>) {
    let mut filtered = checks.iter().rev().filter(|action| {
        before.is_none_or(|before| action.id < before)
            && (ids.is_empty() || ids.contains(&action.id))
            && name.is_none_or(|name| {
                action
                    .project_check
                    .as_ref()
                    .is_some_and(|c| c.name == name)
            })
            && criterion.is_none_or(|id| {
                action
                    .project_check
                    .as_ref()
                    .is_some_and(|c| c.criteria.contains(&id))
            })
    });
    let page: Vec<_> = filtered.by_ref().take(CHECK_PAGE_SIZE).collect();
    let next = filtered
        .next()
        .and_then(|_| page.last().map(|action| action.id));
    (page, next)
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

pub(super) fn validate_verification(
    journal: Option<&ExternalActions>,
    report_workspace: Option<&Workspace>,
    goal: &GoalSnapshot,
    verification: &GoalVerification,
) -> Result<(), String> {
    let sources = &verification.sources;
    if sources.is_empty() {
        if report_workspace.is_some() && verification.passed {
            return Err("read-only workers must provide sources with the report".into());
        }
        return validate_checks(
            journal,
            Some(goal),
            &verification.check_ids,
            verification.passed,
            None,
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
    if journal.is_some() && !checks(journal, Some(goal))?.is_empty() {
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

fn distinct_ids(ids: &[i64]) -> Result<(), String> {
    let unique: std::collections::BTreeSet<_> = ids.iter().copied().collect();
    if ids.len() > 16 || unique.len() != ids.len() || ids.iter().any(|&id| id <= 0) {
        return Err("provide at most 16 distinct positive check IDs per evidence group".into());
    }
    Ok(())
}

fn validate_checks(
    journal: Option<&ExternalActions>,
    goal: Option<&GoalSnapshot>,
    ids: &[i64],
    passed: bool,
    criterion: Option<usize>,
) -> Result<(), String> {
    if ids.is_empty() {
        if journal.is_some() && passed {
            return Err("a passing verification requires check_ids from the operation journal; for a non-executable criterion request operator confirmation".into());
        }
        return Ok(());
    }
    if criterion.is_some() {
        distinct_ids(ids)?;
    }
    let actions = checks(journal, goal)?;
    let journal = journal.ok_or("this session has no operation journal")?;
    let mut all_passed = true;
    let mut named_evidence = false;
    let mut covered = std::collections::BTreeSet::new();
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
        if let Some(check) = &action.project_check {
            if !check.criteria.is_empty()
                && criterion.is_some_and(|id| !check.criteria.contains(&id))
            {
                return Err(format!(
                    "check #{id} does not cover the requested criterion"
                ));
            }
            if passed {
                validate_fresh_project_check(journal, &actions, action)?;
                named_evidence = true;
                covered.extend(check.criteria.iter().copied());
            }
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
    if passed
        && (actions.iter().any(|action| action.project_check.is_some())
            || crate::coordination::has_check_approval(
                journal.workspace_root(),
                journal.operator_home(),
            )
            .map_err(|err| err.to_string())?)
    {
        if !named_evidence {
            return Err("passing verification requires fresh approved project check evidence; ordinary commands cannot replace it".into());
        }
        let missing = match criterion {
            Some(id) => (!covered.contains(&id)).then_some(id),
            None => goal.and_then(|goal| {
                (0..=goal.acceptance().constraints.len()).find(|id| !covered.contains(id))
            }),
        };
        if let Some(id) = missing {
            return Err(format!(
                "no fresh approved project check covers criterion {id}"
            ));
        }
    }
    if passed && !named_evidence {
        // Only fresh, explicitly verified successes can resolve a matching failure.
        // Legacy attempts and interactive terminals have no replayable identity.
        for failed in actions.iter().filter(|a| {
            matches!(
                a.status,
                ExternalActionStatus::Exited { success: false, .. }
            )
        }) {
            if failed.command_version.is_some()
                && actions.iter().any(|retry| {
                    retry.id > failed.id
                        && ids.contains(&retry.id)
                        && retry.kind == failed.kind
                        && retry.executor == failed.executor
                        && retry.command_version == failed.command_version
                })
            {
                continue;
            }
            return Err(format!(
                "ordinary command #{} failed; a later ordinary success cannot reconcile it unless it is an exact retry. Include the successful retry in check_ids or run an approved project check",
                failed.id
            ));
        }
    }
    if passed
        && !named_evidence
        && criterion.is_none()
        && goal.is_some_and(|goal| goal.assignment.is_some())
    {
        // We cannot tell a foreground check from a command that rewrites the
        // deliverable. Do not accept a set that omits a later command.
        if actions
            .last()
            .is_some_and(|latest| !ids.contains(&latest.id))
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
    fn journalled_report_requires_worker_and_live_sources_through_stop() {
        let dir = tempfile::tempdir().unwrap();
        let root = agentor_workspace::WorkspaceRoot::new(dir.path()).unwrap();
        let journal = crate::journal::Journal::open(dir.path().join("db"), "worker", root).unwrap();
        let scope = journal.operation_scope();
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
        std::fs::write(file, "# Guide\nRun cargo check").unwrap();
        assert!(complete().is_err());
        assert!(stop(Some(&workspace)).is_err());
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
            Err("journal conflict".into())
        });
        assert_eq!(data["error"], "journal conflict");
        assert_eq!(data["code"], "goal_persist");
        assert!(data["goal"].is_null());
        assert!(changed.is_none());
        assert!(session.goal().is_none());

        let (_, changed) = invoke(&mut session, &call, None, None, |_| Ok(()));
        assert_eq!(changed.unwrap().id, GoalId(1));
    }
}
