use super::*;

#[test]
fn fresh_rerun_replaces_unknown_evidence_without_rewriting_the_journal()
-> Result<(), Box<dyn Error>> {
    let directory = tempfile::tempdir()?;
    let root = WorkspaceRoot::new(directory.path())?;
    let path = directory.path().join("sessions.db");
    let journal = Journal::open(path.clone(), "owner", root.clone())?;
    let mut session = Session::new(String::new(), String::new(), vec![]);
    session.set_goal(new_goal(
        None,
        GoalSpec {
            outcome: "Run fixture tests".into(),
            constraints: vec![],
        },
    )?);
    let scope = journal.action_scope(&session, None, None);
    let begin = || scope.begin(ExternalActionKind::Exec, CommandExecution::Foreground, None);
    let missing = begin()?;
    let unknown_id = missing.id();
    drop(missing);
    let unrelated = scope.begin(
        ExternalActionKind::WorkflowRun,
        CommandExecution::Foreground,
        None,
    )?;
    let unrelated_id = unrelated.id();
    let failed = begin()?;
    let failed_id = failed.id();
    failed.finish(ExternalActionStatus::Exited {
        success: false,
        exit_code: Some(1),
    })?;
    let rerun = begin()?;
    let passed_id = rerun.id();
    rerun.finish(ExternalActionStatus::Exited {
        success: true,
        exit_code: Some(0),
    })?;

    let mut call = |input: Value| {
        invoke(
            &mut session,
            &ToolCall {
                id: "model".into(),
                name: NAME.into(),
                arguments: input.as_object().unwrap().clone(),
            },
            Some(&scope),
            None,
            |_| Ok(()),
        )
        .0
    };
    let verify = |old, fresh| {
        json!({"action":"verify","id":1,"revision":1,"passed":true,
            "evidence":"Fixture check passed", "check_ids":[fresh],
            "check_replacements":[{"unknown_id":old,"passed_id":fresh,"evidence":"The stopped fixture process ran a repeatable test; its rerun checks the same fixture."}]
        })
    };
    assert!(call(verify(unknown_id, failed_id))["error"].is_string());
    assert!(call(verify(unrelated_id, passed_id))["error"].is_string());
    let verified = call(verify(unknown_id, passed_id));
    assert!(verified["error"].is_null(), "{verified}");
    assert_eq!(
        verified["verification_readiness"]["ready_to_complete"],
        false
    );
    assert!(
        verified["verification_readiness"]["blocker"]
            .as_str()
            .unwrap()
            .contains(&format!("dependent operation {unrelated_id}"))
    );
    let complete = call(json!({"action":"complete","id":1,"revision":1}));
    assert!(complete["error"].is_null(), "{complete}");
    let verified_goal = session.goal().unwrap().snapshot();
    let at_stop = || crate::goal::gate::eligible(&verified_goal, Some(&scope), None);
    let blocked = at_stop().unwrap_err();
    assert!(
        blocked.contains(&format!("dependent operation {unrelated_id}")),
        "{blocked}"
    );
    unrelated.finish(ExternalActionStatus::Completed)?;
    at_stop()?;
    let actions =
        Journal::external_actions(&path, &agentor_storage::SessionId::new("owner")?, &root)?;
    assert_eq!(
        actions.iter().find(|a| a.id == unknown_id).unwrap().status,
        ExternalActionStatus::OutcomeUnknown
    );
    Ok(())
}
