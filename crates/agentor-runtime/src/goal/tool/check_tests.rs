use super::*;
use agentor_protocol::CommandExecution;
use std::error::Error;

/// The tape of the fixture session working in `directory`.
fn owner_tape(
    directory: &std::path::Path,
) -> Result<crate::session_store::SessionTape, Box<dyn Error>> {
    crate::application::session_tape(
        agentor_storage::EnvironmentRoot::at(directory.join("environment")),
        &agentor_storage::SessionId::new("owner")?,
        directory,
    )
}

#[test]
fn only_explicit_checks_must_match_recorded_exits() -> Result<(), Box<dyn Error>> {
    let dir = tempfile::tempdir()?;
    let mut session = Session::new(String::new(), String::new(), vec![]);
    let goal = new_goal(
        None,
        GoalSpec {
            outcome: "Run tests".into(),
            constraints: vec![],
        },
    )?;
    let snapshot = goal.snapshot();
    session.set_goal(goal);
    let scope = crate::session_store::ExternalActions::for_session(
        owner_tape(dir.path())?,
        &session,
        None,
        None,
    );
    let run = |success: bool| -> Result<i64, Box<dyn Error>> {
        let attempt = scope.begin(ExternalActionKind::Exec, CommandExecution::Foreground, None)?;
        let id = attempt.number();
        attempt.finish(ExternalActionStatus::Exited {
            success,
            exit_code: Some(i64::from(!success)),
        })?;
        Ok(id)
    };
    let passed = run(true)?;
    let failed = run(false)?;
    let validate = |ids: &[i64]| validate_checks(Some(&scope), Some(&snapshot), ids, true);
    validate(&[])?;
    validate(&[passed])?;
    assert!(validate(&[failed]).is_err_and(|error| error.contains("recorded check exits")));
    Ok(())
}

#[test]
fn older_checks_are_discoverable_but_not_implicitly_included() -> Result<(), Box<dyn Error>> {
    let dir = tempfile::tempdir()?;
    let mut session = Session::new(String::new(), String::new(), vec![]);
    session.set_goal(new_goal(
        None,
        GoalSpec {
            outcome: "Check the long goal".into(),
            constraints: vec!["First".into(), "Second".into()],
        },
    )?);
    let scope = crate::session_store::ExternalActions::for_session(
        owner_tape(dir.path())?,
        &session,
        None,
        None,
    );
    let mut run = |args: Value| {
        invoke(
            &mut session,
            &ToolCall {
                id: "test".into(),
                name: NAME.into(),
                arguments: args.as_object().unwrap().clone(),
            },
            Some(&scope),
            None,
            |_| Ok(()),
        )
        .0
    };
    let mut ids = vec![];
    for _ in 0..40 {
        let attempt = scope.begin(ExternalActionKind::Exec, CommandExecution::Foreground, None)?;
        ids.push(attempt.number());
        attempt.finish(ExternalActionStatus::Exited {
            exit_code: Some(0),
            success: true,
        })?;
    }
    let state = run(json!({"action":"get"}));
    let readiness = &state["verification_readiness"];
    assert_eq!(readiness["expected_coverage_entries"], 0);
    assert_eq!(readiness["ready_to_complete"], false);
    assert!(
        !state["allowed_actions"]
            .as_array()
            .unwrap()
            .contains(&json!("complete"))
    );
    let first_page = run(json!({"action":"checks"}));
    assert_eq!(
        readiness["eligible_check_ids"],
        first_page["eligible_check_ids"]
    );
    assert_eq!(
        readiness["next_before_check_id"],
        first_page["next_before_check_id"]
    );
    assert_eq!(first_page["checks"].as_array().unwrap().len(), 32);
    let second_page =
        run(json!({"action":"checks", "before_check_id":first_page["next_before_check_id"]}));
    assert_eq!(second_page["checks"].as_array().unwrap().len(), 8);
    let rejected_checks = run(json!({"action":"checks", "id":999, "revision":999,
        "check_ids":[ids[0]], "before_check_id":first_page["next_before_check_id"]}));
    assert_eq!(rejected_checks["code"], "invalid_arguments");
    assert!(rejected_checks.get("checks").is_none());
    assert_eq!(
        rejected_checks["recovery"]["next_call"],
        json!({
            "name":NAME,"arguments":{"action":"checks","check_ids":[ids[0]],
                "before_check_id":first_page["next_before_check_id"]}
        })
    );
    let exact = run(rejected_checks["recovery"]["next_call"]["arguments"].clone());
    let rejected_get = run(json!({"action":"get", "revision":999}));
    assert_eq!(rejected_get["code"], "invalid_arguments");
    assert_eq!(
        rejected_get["recovery"]["next_call"],
        json!({"name":NAME,"arguments":{"action":"get"}})
    );
    let invalid_filter = run(json!({"action":"checks","id":1,"check_ids":[1,1]}));
    assert_eq!(invalid_filter["code"], "invalid_arguments");
    assert!(invalid_filter["recovery"].get("next_call").is_none());
    assert_eq!(exact["checks"][0]["id"], ids[0]);
    assert_eq!(exact["eligible_check_ids"], json!([ids[0]]));
    assert_eq!(
        run(json!({"action":"checks","check_ids":[1,1]}))["code"],
        "invalid_arguments"
    );
    let rejected =
        run(json!({"action":"verify","id":1,"revision":1,"sources":[], "check_ids":[999]}));
    assert!(rejected["error"].is_string());
    assert_eq!(
        rejected["recovery"]["missing_fields"],
        json!(["passed", "evidence"])
    );
    assert_eq!(
        rejected["recovery"]["prohibited_fields"],
        json!(["sources"])
    );
    assert_eq!(rejected["recovery"]["stale_check_ids"], json!([999]));
    assert!(run(json!({"action":"cancel","id":1,"revision":1}))["error"].is_string());
    for (criterion_id, group) in [(1, &ids[0..16]), (2, &ids[16..32])] {
        let result = run(
            json!({"action":"progress", "id":1,"revision":1,"criterion_id":criterion_id,"status":"verified","evidence":"passed","check_ids":group}),
        );
        assert!(result["error"].is_null(), "{result}");
    }
    let verified = run(
        json!({"action":"verify", "id":1,"revision":1,"passed":true,"evidence":"Grouped evidence", "check_ids":&ids[32..]}),
    );
    assert_eq!(
        verified["goal"]["verification"]["check_ids"],
        json!(&ids[32..])
    );
    let manual = run(
        json!({"action":"verify", "id":1,"revision":1,"passed":true,"evidence":"Reviewed both results"}),
    );
    assert!(manual["error"].is_null(), "{manual}");
    assert_eq!(manual["verification_readiness"]["ready_to_complete"], true);
    assert!(
        manual["allowed_actions"]
            .as_array()
            .unwrap()
            .contains(&json!("complete"))
    );
    assert!(manual["goal"]["verification"].get("check_ids").is_none());
    let completed = run(json!({"action":"complete", "id":1,"revision":1}));
    assert!(completed["error"].is_null(), "{completed}");
    assert_eq!(completed["completion"]["status"], "requested");
    assert_eq!(completed["goal"]["status"], "active");
    let conflict = run(json!({"action":"start", "outcome":"Next step", "title":"P1"}));
    assert_eq!(conflict["goal"], completed["goal"]);
    let retry = &conflict["recovery"]["next_call"]["arguments"];
    assert_eq!(retry["title"], "P1");
    let revised = run(retry.clone());
    assert_eq!(revised["goal"]["id"], 1);
    assert_eq!(revised["goal"]["revision"], 2);
    assert_eq!(
        revised["verification_readiness"]["ready_to_complete"],
        false
    );
    assert_eq!(revised["goal"]["spec"]["outcome"], "Next step");
    Ok(())
}

#[test]
fn checks_explain_which_passed_results_are_still_current() -> Result<(), Box<dyn Error>> {
    let dir = tempfile::tempdir()?;
    let mut session = Session::new(String::new(), String::new(), vec![]);
    let mut goal = new_goal(
        None,
        GoalSpec {
            outcome: "Verify edits".into(),
            constraints: vec![],
        },
    )?;
    session.set_goal(Goal::from_snapshot(goal.snapshot())?);
    let scope = crate::session_store::ExternalActions::for_session(
        owner_tape(dir.path())?,
        &session,
        None,
        None,
    );
    let shell = || -> Result<i64, Box<dyn Error>> {
        let attempt = scope.begin(
            ExternalActionKind::Shell,
            CommandExecution::Foreground,
            None,
        )?;
        let id = attempt.number();
        attempt.finish(ExternalActionStatus::Exited {
            success: true,
            exit_code: Some(0),
        })?;
        Ok(id)
    };
    let stale = shell()?;
    goal.invalidate_checks(Some(stale));
    session.set_goal(goal);
    let fresh = shell()?;
    let mut run = |args: Value| {
        invoke(
            &mut session,
            &ToolCall {
                id: "test".into(),
                name: NAME.into(),
                arguments: args.as_object().unwrap().clone(),
            },
            Some(&scope),
            None,
            |_| Ok(()),
        )
        .0
    };
    let report = run(json!({"action":"checks", "check_ids":[stale, fresh]}));
    assert_eq!(report["eligible_check_ids"], json!([fresh]));
    let state = run(json!({"action":"get"}));
    assert_eq!(
        state["verification_readiness"]["eligible_check_ids"],
        json!([fresh])
    );
    assert_eq!(
        state["verification_readiness"]["stale_check_ids"],
        json!([stale])
    );
    assert_eq!(report["stale_check_ids"], json!([stale]));
    assert_eq!(
        report["stale_check_reasons"][stale.to_string()],
        "predates_later_operation"
    );
    let no_criteria = run(
        json!({"action":"progress","id":1,"revision":1,"criterion_id":1,"status":"in_progress"}),
    );
    assert_eq!(
        no_criteria["recovery"]["criterion_ids"],
        json!({"acceptance":[], "plan":[]})
    );
    let verified = run(json!({"action":"verify","id":1,"revision":1,"passed":true,
        "evidence":"Current tests passed", "check_ids":report["eligible_check_ids"]}));
    assert!(verified["error"].is_null(), "{verified}");
    Ok(())
}

mod replacement;
