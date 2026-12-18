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

pub(crate) const NAME: &str = "session_goal";
const OUTCOME_CHARS: usize = 512;
const CONSTRAINT_CHARS: usize = 2048;
const MAX_CRITERIA: usize = 16;
const EVIDENCE_CHARS: usize = 4096;
const COVERAGE_CHARS: usize = 512;

pub(crate) fn definition() -> ToolDefinition {
    ToolDefinition {
        name: NAME.into(),
        description: Some(concat!(
            "Start substantive work with outcome and fixed constraints. get shows the original assignment; revise changes only the plan. continue resumes it, not for side questions. ",
            "Use current id and revision. verify requires passed, evidence and ordered coverage (original outcome then each constraint). Use check_ids from checks for executable work. ",
            "Use progress with criterion_id (1-based fixed constraint) and status as work changes. For verified include evidence and checks or sources as for verify. Progress does not replace verify. ",
            "Read-only workers: report in evidence with sources (relative path, 1-based line, exact full line quote). ",
            "Fix failures and reverify. complete commits at Stop. Use question for input or blocked with evidence for an unavoidable obstacle. Only the operator cancels bound work."
        ).into()),
        parameters: Map::from_iter([
            ("type".into(), json!("object")),
            ("additionalProperties".into(), json!(false)),
            ("required".into(), json!(["action"])),
            ("properties".into(), json!({
                "action": {"enum": ["get", "checks", "start", "revise", "progress", "verify", "complete", "cancel", "continue", "blocked"]},
                "criterion_id": {"type":"integer", "minimum":1},
                "status": {"enum":["pending","in_progress","verified","failed","blocked"]},
                "id": {"type": "integer", "minimum": 1},
                "revision": {"type": "integer", "minimum": 1},
                "outcome": {"type": "string", "minLength":1, "maxLength":OUTCOME_CHARS, "description": format!("Requested result in the user's language, up to {OUTCOME_CHARS} characters.")},
                "check_ids": {"type":"array","maxItems":16,"uniqueItems":true,"items":{"type":"integer","minimum":1}},
                "sources": {"type":"array", "minItems":1, "maxItems":8, "uniqueItems":true, "items":{
                    "type":"object", "additionalProperties":false, "required":["path","line","quote"],
                    "properties":{
                        "path":{"type":"string","maxLength":512},
                        "line":{"type":"integer","minimum":1},
                        "quote":{"type":"string","maxLength":512}
                    }
                }},
                "passed": {"type": "boolean"},
                "evidence": {"type": "string", "maxLength": EVIDENCE_CHARS, "description":format!("Observed result: up to {COVERAGE_CHARS} characters for progress, {EVIDENCE_CHARS} for verify or blocked.")},
                "coverage": {"type": "array", "maxItems": MAX_CRITERIA + 1, "items": {"type": "string", "maxLength": COVERAGE_CHARS}},
                "constraints": {"type": "array", "maxItems": MAX_CRITERIA, "description":format!("User requirements and observable acceptance criteria only. Optional; up to {MAX_CRITERIA} entries, {CONSTRAINT_CHARS} characters TOTAL."),"items": {"type": "string", "minLength":1, "maxLength":CONSTRAINT_CHARS}}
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
        .and_then(|request| apply(before.as_ref(), request, journal, report_workspace))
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
    report_workspace: Option<&Workspace>,
) -> Result<Option<Goal>, String> {
    match request {
        Request::Get | Request::Checks => Ok(None),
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
            if verified || status == CriterionStatus::Failed {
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
                sources,
            };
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

fn validate_checks(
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
) -> Result<&GoalSnapshot, String> {
    let goal = previous
        .filter(|goal| goal.id == id)
        .ok_or("goal ID does not match the current goal")?;
    if goal.revision != revision || goal.status != GoalStatus::Active {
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
        let props = &definition().parameters["properties"];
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
        assert_eq!(data, json!({"error": "journal conflict", "goal": null}));
        assert!(changed.is_none());
        assert!(session.goal().is_none());

        let (_, changed) = invoke(&mut session, &call, None, None, |_| Ok(()));
        assert_eq!(changed.unwrap().id, GoalId(1));
    }
}
