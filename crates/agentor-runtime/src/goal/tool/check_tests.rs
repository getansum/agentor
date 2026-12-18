use super::*;
use crate::journal::Journal;
use agentor_protocol::CommandExecution;
use agentor_workspace::WorkspaceRoot;
use std::error::Error;

#[test]
fn unapproved_profile_allows_ordinary_evidence_but_not_failed_exits() -> Result<(), Box<dyn Error>>
{
    let dir = tempfile::tempdir()?;
    let home = tempfile::tempdir()?;
    let root = WorkspaceRoot::new(dir.path())?;
    std::fs::create_dir(root.as_path().join(".agentor"))?;
    let contract = root.as_path().join(".agentor/checks.json");
    std::fs::write(
        &contract,
        r#"{"test":{"script":"cargo test","criteria":[0],"inputs":[]}}"#,
    )?;
    let journal = Journal::open(dir.path().join("sessions.db"), "owner", root.clone())?
        .with_operator_home(Some(home.path()));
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
    let scope = journal.action_scope(&session, None, None);
    let run = |success: bool| -> Result<i64, Box<dyn Error>> {
        let attempt = scope.begin(ExternalActionKind::Exec, CommandExecution::Foreground, None)?;
        let id = attempt.id();
        attempt.finish(ExternalActionStatus::Exited {
            success,
            exit_code: Some(i64::from(!success)),
        })?;
        Ok(id)
    };
    let failed = run(false)?;
    let result = validate_checks(Some(&scope), Some(&snapshot), &[failed], true, None);
    assert!(result.is_err_and(|error| error.contains("recorded check exits")));
    let passed = run(true)?;
    assert!(
        validate_checks(Some(&scope), Some(&snapshot), &[passed], true, None)
            .is_err_and(|error| error.contains("a later ordinary success cannot reconcile it"))
    );
    let (digest, _) = crate::coordination::inspect_check_contract(&root)?;
    crate::coordination::approve_check_contract(&root, home.path(), &digest)?;
    let check_ordinary = || validate_checks(Some(&scope), Some(&snapshot), &[passed], true, None);
    assert!(check_ordinary().is_err_and(|error| error.contains("fresh approved project check")));
    std::fs::remove_file(contract)?;
    assert!(check_ordinary().is_err_and(|error| error.contains("fresh approved project check")));
    Ok(())
}

#[test]
fn only_a_verified_exact_retry_resolves_an_ordinary_failure() -> Result<(), Box<dyn Error>> {
    let dir = tempfile::tempdir()?;
    let root = WorkspaceRoot::new(dir.path())?;
    let journal = Journal::open(dir.path().join("sessions.db"), "owner", root)?;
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
    let scope = journal.action_scope(&session, None, None);
    let run = |arg: &str, success: bool| -> Result<i64, Box<dyn Error>> {
        let cmd = crate::process::LocalCommand::direct("/bin/test".into(), vec![arg.into()]);
        let attempt = scope.begin_checked(
            ExternalActionKind::Exec,
            CommandExecution::Foreground,
            None,
            None,
            Some(cmd.command_version()),
        )?;
        let id = attempt.id();
        attempt.finish(ExternalActionStatus::Exited {
            success,
            exit_code: Some(i64::from(!success)),
        })?;
        Ok(id)
    };
    let verify = |ids: &[i64]| validate_checks(Some(&scope), Some(&snapshot), ids, true, None);
    let prior = run("a", true)?;
    run("a", false)?;
    let unrelated = run("b", true)?;
    assert!(verify(&[prior, unrelated]).is_err());
    let retry = run("a", true)?;
    verify(&[retry])?;
    let latest = run("b", true)?;
    assert!(verify(&[latest]).is_err());
    verify(&[retry, latest])?;
    Ok(())
}

#[test]
fn older_checks_are_discoverable_and_verified_groups_survive_completion()
-> Result<(), Box<dyn Error>> {
    let dir = tempfile::tempdir()?;
    let root = WorkspaceRoot::new(dir.path().canonicalize()?)?;
    let journal = Journal::open(dir.path().join("sessions.db"), "owner", root)?;
    let mut session = Session::new(String::new(), String::new(), vec![]);
    session.set_goal(new_goal(
        None,
        GoalSpec {
            outcome: "Check the long goal".into(),
            constraints: vec!["First".into(), "Second".into()],
        },
    )?);
    let scope = journal.action_scope(&session, None, None);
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
        ids.push(attempt.id());
        attempt.finish(ExternalActionStatus::Exited {
            exit_code: Some(0),
            success: true,
        })?;
    }
    let first_page = run(json!({"action":"checks"}));
    assert_eq!(first_page["checks"].as_array().unwrap().len(), 32);
    let second_page =
        run(json!({"action":"checks", "before_check_id":first_page["next_before_check_id"]}));
    assert_eq!(second_page["checks"].as_array().unwrap().len(), 8);
    let exact = run(json!({"action":"checks", "check_ids":[ids[0]]}));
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
    assert_eq!(verified["goal"]["verification"]["check_ids"], json!(ids));
    let completed = run(json!({"action":"complete", "id":1,"revision":1}));
    assert!(completed["error"].is_null(), "{completed}");
    Ok(())
}
