use std::error::Error;

use serde::{Deserialize, Serialize};

use crate::{
    DependencyResultsError, OwnedWorkflowRun, RunError, RunReplayError, RunTransition, StepId,
    StepOutcome, StepSpec, StepStatus, Workflow, WorkflowError, WorkflowMetadata, WorkflowRun,
    WorkflowSpec,
};

const FEATURE: &str = r#"
[workflow]
name = "feature"

[[steps]]
id = "implement"
agent = "developer"
prompt = "Реализуй задачу: {{input}}. Сохрани снимок результата."

[[steps]]
id = "test"
agent = "tester"
depends_on = ["implement"]
prompt = "Проверь снимок реализации и сохрани отчёт."

[[steps]]
id = "review"
agent = "reviewer"
depends_on = ["implement"]
prompt = "Проведи независимое ревью того же снимка."

[[steps]]
id = "finalize"
agent = "developer"
depends_on = ["test", "review"]
prompt = "Разбери замечания и результаты проверок."
"#;

fn spec(steps: &[(&str, &[&str])]) -> Result<WorkflowSpec, Box<dyn Error>> {
    let steps = steps
        .iter()
        .map(|(id, dependencies)| {
            Ok(StepSpec {
                id: StepId::new(*id)?,
                agent: "developer".into(),
                prompt: "Prepare a report".into(),
                read_only_tools: false,
                delegate: None,
                mcp: None,
                depends_on: dependencies
                    .iter()
                    .map(|id| StepId::new(*id))
                    .collect::<Result<_, _>>()?,
            })
        })
        .collect::<Result<_, crate::InvalidStepId>>()?;
    Ok(WorkflowSpec {
        workflow: WorkflowMetadata {
            name: "feature".into(),
        },
        steps,
    })
}

fn ready_ids<'a, T>(run: &WorkflowRun<'a, T>) -> Vec<&'a str> {
    run.ready_steps().map(|step| step.id.as_str()).collect()
}

#[test]
fn rejects_invalid_ids_in_code_and_toml() {
    for value in ["", " two", "two steps", "two\u{2003}steps", "step\0"] {
        assert_eq!(
            StepId::new(value).err().map(|error| error.value),
            Some(value.into())
        );
    }
    for source in [
        FEATURE.replace("id = \"implement\"", "id = \"\""),
        FEATURE.replace("[\"implement\"]", "[\"invalid id\"]"),
        FEATURE.replace("depends_on =", "depnds_on ="),
    ] {
        assert!(matches!(
            Workflow::from_toml(&source),
            Err(WorkflowError::Toml(_))
        ));
    }
}

#[test]
fn workflow_spec_round_trips_and_requires_graph_validation() -> Result<(), Box<dyn Error>> {
    let original = Workflow::from_toml(FEATURE)?;
    let encoded = toml::to_string(original.spec())?;
    let restored = Workflow::new(toml::from_str(&encoded)?)?;
    assert_eq!(restored.spec(), original.spec());

    let invalid_graph = FEATURE.replace("[\"implement\"]", "[\"missing\"]");
    let restored_spec: WorkflowSpec = toml::from_str(&invalid_graph)?;
    assert!(matches!(
        Workflow::new(restored_spec),
        Err(WorkflowError::UnknownDependency { dependency, .. }) if dependency.as_str() == "missing"
    ));
    Ok(())
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
struct TransitionLog {
    transitions: Vec<RunTransition<String>>,
}

#[test]
fn run_transitions_round_trip_and_replay() -> Result<(), Box<dyn Error>> {
    let fixture = r#"
        transitions = [
            { start = { step = "implement" } },
            { finish = { step = "implement", outcome = { succeeded = "snapshot" } } },
            { start = { step = "test" } },
            { finish = { step = "test", outcome = { failed = { reason = "check failed", partial = "log" } } } },
            { start = { step = "review" } },
            { finish = { step = "review", outcome = { failed = { reason = "no report" } } } },
        ]
    "#;
    let log: TransitionLog = toml::from_str(fixture)?;
    let encoded = toml::to_string(&log)?;
    assert_eq!(toml::from_str::<toml::Table>(&encoded)?, fixture.parse()?);
    let restored: TransitionLog = toml::from_str(&encoded)?;
    assert_eq!(restored, log);
    let run = OwnedWorkflowRun::replay(Workflow::from_toml(FEATURE)?, restored.transitions)?;
    assert_eq!(
        run.status(&StepId::new("test")?),
        Some(&StepStatus::Finished(StepOutcome::Failed {
            reason: "check failed".into(),
            partial: Some("log".into()),
        }))
    );
    Ok(())
}

#[test]
fn deserializing_transitions_checks_step_ids() {
    for transition in [
        r#"{ start = { step = "" } }"#,
        r#"{ finish = { step = "bad id", outcome = { succeeded = "snapshot" } } }"#,
    ] {
        let input = format!("transitions = [{transition}]");
        assert!(matches!(
            toml::from_str::<TransitionLog>(&input),
            Err(error) if error.to_string().contains("step ID must be nonempty")
        ));
    }
}

#[test]
fn rejects_duplicate_ids_and_invalid_dependencies() -> Result<(), Box<dyn Error>> {
    let first = StepId::new("first")?;
    let missing = StepId::new("missing")?;
    assert!(matches!(
        Workflow::new(spec(&[("first", &[]), ("first", &[])])?),
        Err(WorkflowError::DuplicateStep(id)) if id == first
    ));
    assert!(matches!(
        Workflow::new(spec(&[("first", &["missing"])])?),
        Err(WorkflowError::UnknownDependency { step, dependency })
            if step == first && dependency == missing
    ));
    assert!(matches!(
        Workflow::new(spec(&[
            ("next", &["first", "second", "first", "missing"]),
            ("first", &[]),
            ("second", &[]),
        ])?),
        Err(WorkflowError::DuplicateDependency { step, dependency })
            if step.as_str() == "next" && dependency == first
    ));
    Ok(())
}

#[test]
fn rejects_cycles_including_self_dependencies() -> Result<(), Box<dyn Error>> {
    let workflow = Workflow::new(spec(&[
        ("downstream", &["one"]),
        ("one", &["two"]),
        ("root", &[]),
        ("two", &["one", "root"]),
    ])?);
    assert!(matches!(
        workflow,
        Err(WorkflowError::Cycle { unresolved })
            if unresolved.iter().map(StepId::as_str).eq(["downstream", "one", "two"])
    ));
    assert!(matches!(
        Workflow::new(spec(&[("one", &["one"])])?),
        Err(WorkflowError::Cycle { unresolved }) if unresolved == [StepId::new("one")?]
    ));
    Ok(())
}

#[test]
fn topological_order_keeps_pending_ready_steps_ahead_of_new_ones() -> Result<(), Box<dyn Error>> {
    let definition = spec(&[
        ("join", &["review", "test"]),
        ("test", &["implement"]),
        ("review", &["implement"]),
        ("implement", &[]),
        ("audit", &[]),
    ])?;
    let workflow = Workflow::new(definition.clone())?;
    assert!(workflow.topological_order().map(StepId::as_str).eq([
        "implement",
        "audit",
        "test",
        "review",
        "join"
    ]));
    assert_eq!(workflow.spec(), &definition);
    assert_eq!(Workflow::new(spec(&[])?)?.topological_order().len(), 0);
    Ok(())
}

#[test]
fn releases_parallel_steps_and_waits_for_all_dependencies() -> Result<(), Box<dyn Error>> {
    let workflow = Workflow::from_toml(FEATURE)?;
    let implement = StepId::new("implement")?;
    let test = StepId::new("test")?;
    let review = StepId::new("review")?;
    let finalize = StepId::new("finalize")?;
    assert_eq!(workflow.spec().workflow.name, "feature");
    assert!(workflow.step(&implement).is_some_and(|step| {
        step.agent == "developer" && step.depends_on.is_empty() && step.prompt.contains("{{input}}")
    }));

    let mut run = WorkflowRun::new(&workflow);
    assert_eq!(ready_ids(&run), ["implement"]);
    assert_eq!(run.start(&test), Err(RunError::NotReady(test.clone())));
    assert_eq!(
        run.finish(&implement, StepOutcome::Succeeded("unstarted")),
        Err(RunError::NotRunning(implement.clone()))
    );
    run.start(&implement)?;
    assert_eq!(
        run.start(&implement),
        Err(RunError::NotReady(implement.clone()))
    );
    assert!(ready_ids(&run).is_empty());
    assert!(!run.is_finished());
    run.finish(&implement, StepOutcome::Succeeded("snapshot"))?;
    assert_eq!(ready_ids(&run), ["test", "review"]);
    run.start(&test)?;
    run.start(&review)?;
    run.finish(&review, StepOutcome::Succeeded("review report"))?;
    assert_eq!(
        run.finish(&review, StepOutcome::Succeeded("duplicate report")),
        Err(RunError::NotRunning(review.clone()))
    );
    assert_eq!(run.status(&finalize), Some(&StepStatus::Pending));
    run.finish(&test, StepOutcome::Succeeded("test report"))?;
    assert_eq!(ready_ids(&run), ["finalize"]);
    run.start(&finalize)?;
    run.finish(&finalize, StepOutcome::Succeeded("final report"))?;
    assert!(run.is_finished());
    assert_eq!(
        run.status(&implement),
        Some(&StepStatus::Finished(StepOutcome::Succeeded("snapshot")))
    );
    assert_eq!(ready_ids(&WorkflowRun::<()>::new(&workflow)), ["implement"]);
    Ok(())
}

#[test]
fn an_owned_run_keeps_the_definition_and_advances_dependencies() -> Result<(), Box<dyn Error>> {
    let mut run = OwnedWorkflowRun::from_workflow(Workflow::from_toml(FEATURE)?);
    let implement = StepId::new("implement")?;
    assert_eq!(run.workflow().spec().workflow.name, "feature");
    assert!(
        run.ready_steps()
            .map(|step| step.id.as_str())
            .eq(["implement"])
    );
    run.start(&implement)?;
    run.finish(&implement, StepOutcome::Succeeded("snapshot"))?;
    assert!(
        run.ready_steps()
            .map(|step| step.id.as_str())
            .eq(["test", "review"])
    );
    Ok(())
}

#[test]
fn dependency_results_borrow_only_successful_direct_results_in_list_order()
-> Result<(), Box<dyn Error>> {
    #[derive(Debug, PartialEq, Eq)]
    struct Report(&'static str);

    let workflow = Workflow::new(spec(&[
        ("root", &[]),
        ("first", &["root"]),
        ("second", &["root"]),
        ("join", &["second", "first"]),
    ])?)?;
    let root = StepId::new("root")?;
    let first = StepId::new("first")?;
    let second = StepId::new("second")?;
    let join = StepId::new("join")?;
    let wrong_case = StepId::new("Join")?;
    let mut run = WorkflowRun::new(&workflow);
    assert!(run.dependency_results(&root)?.is_empty());
    assert_eq!(
        run.dependency_results(&wrong_case),
        Err(DependencyResultsError::UnknownStep(wrong_case))
    );
    assert_eq!(
        run.dependency_results(&join),
        Err(DependencyResultsError::Unavailable {
            step: join.clone(),
            dependency: second.clone(),
        })
    );

    run.start(&root)?;
    run.finish(&root, StepOutcome::Succeeded(Report("snapshot")))?;
    run.start(&first)?;
    run.finish(&first, StepOutcome::Succeeded(Report("first report")))?;
    run.start(&second)?;
    assert_eq!(
        run.dependency_results(&join),
        Err(DependencyResultsError::Unavailable {
            step: join.clone(),
            dependency: second.clone(),
        })
    );
    run.finish(&second, StepOutcome::Succeeded(Report("second report")))?;
    assert_eq!(
        run.dependency_results(&join)?,
        [
            (&second, &Report("second report")),
            (&first, &Report("first report")),
        ]
    );
    assert_eq!(run.status(&join), Some(&StepStatus::Ready));

    let selected = run.ready_step(&join)?;
    assert!(std::ptr::eq(selected.step, &workflow.spec().steps[3]));
    assert_eq!(selected.dependency_results, run.dependency_results(&join)?);
    assert_eq!(run.status(&join), Some(&StepStatus::Ready));

    let mut owned = OwnedWorkflowRun::from_workflow(workflow);
    owned.start(&root)?;
    owned.finish(&root, StepOutcome::Succeeded(Report("snapshot")))?;
    owned.start(&second)?;
    owned.finish(&second, StepOutcome::Succeeded(Report("second report")))?;
    owned.start(&first)?;
    owned.finish(
        &first,
        StepOutcome::Failed {
            reason: "check failed".into(),
            partial: Some(Report("partial report")),
        },
    )?;
    assert_eq!(
        owned.dependency_results(&join),
        Err(DependencyResultsError::Unavailable {
            step: join.clone(),
            dependency: first.clone(),
        })
    );
    assert_eq!(
        owned.status(&join),
        Some(&StepStatus::Blocked { failed_step: first })
    );
    Ok(())
}

#[test]
fn ready_step_selects_by_exact_id_and_rejects_non_ready_states() -> Result<(), Box<dyn Error>> {
    struct Report(&'static str);

    let mut run = OwnedWorkflowRun::from_workflow(Workflow::from_toml(FEATURE)?);
    let implement = StepId::new("implement")?;
    let wrong_case = StepId::new("Implement")?;
    let test = StepId::new("test")?;
    let review = StepId::new("review")?;
    let finalize = StepId::new("finalize")?;

    assert_eq!(
        run.ready_step(&wrong_case).err(),
        Some(RunError::UnknownStep(wrong_case))
    );
    assert_eq!(
        run.ready_step(&test).err(),
        Some(RunError::NotReady(test.clone()))
    );
    assert!(run.ready_step(&implement)?.dependency_results.is_empty());

    run.start(&implement)?;
    assert_eq!(
        run.ready_step(&implement).err(),
        Some(RunError::NotReady(implement.clone()))
    );
    run.finish(&implement, StepOutcome::Succeeded(Report("snapshot")))?;
    assert_eq!(
        run.ready_step(&implement).err(),
        Some(RunError::NotReady(implement.clone()))
    );

    let selected = run.ready_step(&review)?;
    assert_eq!(selected.step.id, review);
    assert_eq!(selected.dependency_results.len(), 1);
    let (dependency, result) = selected.dependency_results[0];
    assert_eq!(dependency, &implement);
    assert_eq!(result.0, "snapshot");
    assert!(matches!(
        run.status(&implement),
        Some(StepStatus::Finished(StepOutcome::Succeeded(stored))) if std::ptr::eq(result, stored)
    ));
    assert!(matches!(run.status(&review), Some(StepStatus::Ready)));
    assert!(matches!(run.status(&test), Some(StepStatus::Ready)));

    run.start(&test)?;
    run.finish(
        &test,
        StepOutcome::Failed {
            reason: "check failed".into(),
            partial: Some(Report("partial report")),
        },
    )?;
    assert_eq!(
        run.ready_step(&finalize).err(),
        Some(RunError::NotReady(finalize))
    );
    Ok(())
}

#[test]
fn replay_restores_results_and_allows_running_steps_to_finish() -> Result<(), Box<dyn Error>> {
    let implement = StepId::new("implement")?;
    let test = StepId::new("test")?;
    let review = StepId::new("review")?;
    let finalize = StepId::new("finalize")?;
    let mut run = OwnedWorkflowRun::replay(
        Workflow::from_toml(FEATURE)?,
        [
            RunTransition::Start {
                step: implement.clone(),
            },
            RunTransition::Finish {
                step: implement.clone(),
                outcome: StepOutcome::Succeeded("snapshot"),
            },
            RunTransition::Start { step: test.clone() },
        ],
    )?;
    assert_eq!(run.status(&test), Some(&StepStatus::Running));
    assert_eq!(run.status(&finalize), Some(&StepStatus::Pending));
    assert_eq!(
        run.status(&implement),
        Some(&StepStatus::Finished(StepOutcome::Succeeded("snapshot")))
    );
    assert!(run.ready_steps().map(|step| &step.id).eq([&review]));
    run.finish(&test, StepOutcome::Succeeded("test report"))?;
    run.start(&review)?;
    run.finish(&review, StepOutcome::Succeeded("review report"))?;
    assert!(run.ready_steps().map(|step| &step.id).eq([&finalize]));
    Ok(())
}

#[test]
fn replay_preserves_failure_details_and_order() -> Result<(), Box<dyn Error>> {
    let first = StepId::new("first")?;
    let second = StepId::new("second")?;
    let failure = StepOutcome::Failed {
        reason: "second failed".into(),
        partial: Some("log"),
    };
    let run = OwnedWorkflowRun::replay(
        Workflow::new(spec(&[
            ("first", &[]),
            ("second", &[]),
            ("join", &["first", "second"]),
        ])?)?,
        [
            RunTransition::Start {
                step: first.clone(),
            },
            RunTransition::Start {
                step: second.clone(),
            },
            RunTransition::Finish {
                step: second.clone(),
                outcome: failure.clone(),
            },
            RunTransition::Finish {
                step: first,
                outcome: StepOutcome::Failed {
                    reason: "first failed".into(),
                    partial: None,
                },
            },
        ],
    )?;
    assert_eq!(run.status(&second), Some(&StepStatus::Finished(failure)));
    assert_eq!(
        run.status(&StepId::new("join")?),
        Some(&StepStatus::Blocked {
            failed_step: second,
        })
    );
    assert!(run.is_finished());
    Ok(())
}

#[test]
fn replay_reports_the_first_invalid_transition() -> Result<(), Box<dyn Error>> {
    let implement = StepId::new("implement")?;
    let test = StepId::new("test")?;
    let missing = StepId::new("missing")?;
    let result = OwnedWorkflowRun::replay(
        Workflow::from_toml(FEATURE)?,
        [
            RunTransition::Start { step: implement },
            RunTransition::Finish {
                step: test.clone(),
                outcome: StepOutcome::Succeeded(()),
            },
            RunTransition::Start { step: missing },
        ],
    );
    assert_eq!(
        result.err(),
        Some(RunReplayError {
            index: 1,
            source: RunError::NotRunning(test),
        })
    );
    Ok(())
}

#[test]
fn blocks_only_descendants_and_preserves_the_first_failure() -> Result<(), Box<dyn Error>> {
    let workflow = Workflow::new(spec(&[
        ("publish", &["merge"]),
        ("test", &["implement"]),
        ("merge", &["test", "review", "audit"]),
        ("review", &[]),
        ("implement", &[]),
        ("audit", &[]),
        ("notes", &[]),
    ])?)?;
    let mut run = WorkflowRun::new(&workflow);
    let implement = StepId::new("implement")?;
    let review = StepId::new("review")?;
    let audit = StepId::new("audit")?;
    let notes = StepId::new("notes")?;
    let missing = StepId::new("missing")?;
    assert_eq!(run.status(&missing), None);
    assert_eq!(run.start(&missing), Err(RunError::UnknownStep(missing)));

    run.start(&review)?;
    run.start(&implement)?;
    run.start(&audit)?;
    let failure = StepOutcome::Failed {
        reason: "build failed".into(),
        partial: Some("build log"),
    };
    run.finish(&implement, failure.clone())?;
    assert_eq!(run.status(&review), Some(&StepStatus::Running));
    assert_eq!(ready_ids(&run), ["notes"]);
    run.finish(
        &review,
        StepOutcome::Failed {
            reason: "snapshot unavailable".into(),
            partial: None,
        },
    )?;
    run.finish(&audit, StepOutcome::Succeeded("audit report"))?;
    for blocked in ["test", "merge", "publish"] {
        let blocked = StepId::new(blocked)?;
        assert_eq!(
            run.status(&blocked),
            Some(&StepStatus::Blocked {
                failed_step: implement.clone(),
            })
        );
        assert_eq!(
            run.start(&blocked),
            Err(RunError::NotReady(blocked.clone()))
        );
    }
    assert_eq!(
        run.finish(&implement, StepOutcome::Succeeded("replacement")),
        Err(RunError::NotRunning(implement.clone()))
    );
    assert_eq!(run.status(&implement), Some(&StepStatus::Finished(failure)));
    assert!(!run.is_finished());
    run.start(&notes)?;
    run.finish(&notes, StepOutcome::Succeeded("notes"))?;
    assert!(run.is_finished());
    Ok(())
}
