use std::error::Error;

use agentor_core::{DeletionPolicy, PermissionMode, PermissionPolicy, WorkspaceTrust};
use agentor_tools::Workspace;
use agentor_workflows::{StepId, StepOutcome, StepStatus};

use super::super::{
    CloseMode, ManualWorkflowRuns, WorkflowCommand, WorkflowOpenError, WorkflowRunError,
};
use super::*;

const PLAN: &str = "[workflow]\nname = 'plan'\n\
    [[steps]]\nid = 'build'\nagent = 'dev'\nprompt = 'private prompt'\n\
    [[steps]]\nid = 'review'\nagent = 'dev'\nprompt = ''\ndepends_on = ['build']";

fn plan() -> Workflow {
    Workflow::from_toml(PLAN).expect("workflow")
}

fn build() -> StepId {
    StepId::new("build").expect("step id")
}

fn start() -> RunTransition<String> {
    RunTransition::Start { step: build() }
}

fn finish() -> RunTransition<String> {
    RunTransition::Finish {
        step: build(),
        outcome: StepOutcome::Succeeded("done".into()),
    }
}

#[test]
fn a_reopened_session_continues_only_the_run_it_left_open() -> Result<(), Box<dyn Error>> {
    let tape = SessionTape::in_memory()?;
    let mut runs = ManualWorkflowRuns::of(tape.clone())?;
    runs.open(plan())?;
    runs.apply(start())?;
    // A rejected transition is not recorded: the tape replays without it.
    assert!(matches!(
        runs.apply(start()),
        Err(WorkflowRunError::Transition(RunError::NotReady(_)))
    ));

    let mut reopened = ManualWorkflowRuns::of(tape.clone())?;
    assert_eq!(reopened.snapshot(), runs.snapshot());
    assert!(matches!(
        reopened.open(plan()),
        Err(WorkflowOpenError::AlreadyOpen(_))
    ));
    reopened.apply(finish())?;
    let reopened = ManualWorkflowRuns::of(tape.clone())?;
    let run = reopened.active().expect("open run");
    assert_eq!(
        run.status(&build()),
        Some(&StepStatus::Finished(StepOutcome::Succeeded("done".into())))
    );

    let mut reopened = reopened;
    reopened.close(CloseMode::DiscardUnfinished)?;
    assert!(ManualWorkflowRuns::of(tape.clone())?.active().is_none());
    reopened.open(plan())?;
    let (_, transitions) = reopened.snapshot().expect("new run");
    assert!(transitions.is_empty());
    assert_eq!(
        ManualWorkflowRuns::of(tape)?.snapshot(),
        reopened.snapshot()
    );
    Ok(())
}

#[test]
fn a_loaded_snapshot_is_saved_with_the_transitions_it_had() -> Result<(), Box<dyn Error>> {
    let directory = tempfile::tempdir()?;
    let workspace = Workspace::new(directory.path())?;
    let policy = PermissionPolicy::new(
        PermissionMode::ReadWrite,
        DeletionPolicy::Deny,
        WorkspaceTrust::Undecided,
    );
    let path = std::path::Path::new("run.json");
    let mut runs = ManualWorkflowRuns::of(SessionTape::in_memory()?)?;
    runs.open(plan())?;
    runs.apply(start())?;
    runs.apply(finish())?;
    runs.execute(WorkflowCommand::Save(path), &workspace, policy)?;

    let tape = SessionTape::in_memory()?;
    let mut loaded = ManualWorkflowRuns::of(tape.clone())?;
    loaded.execute(WorkflowCommand::Load(path), &workspace, policy)?;
    std::fs::remove_file(directory.path().join(path))?;
    assert_eq!(ManualWorkflowRuns::of(tape)?.snapshot(), runs.snapshot());
    Ok(())
}

#[test]
fn a_change_that_cannot_be_saved_does_not_happen() -> Result<(), Box<dyn Error>> {
    let tape = SessionTape::in_memory()?;
    let mut runs = ManualWorkflowRuns::of(tape.clone())?;
    runs.open(plan())?;
    runs.apply(start())?;
    let mut idle = ManualWorkflowRuns::of(SessionTape::in_memory()?)?;
    for tape in [&tape, &idle.tape] {
        let store = tape.storage().clone();
        std::thread::spawn(move || {
            let _held = store.lock().expect("store");
            panic!("poison the environment lock");
        })
        .join()
        .expect_err("the holder panicked");
    }

    assert!(matches!(
        runs.apply(finish()),
        Err(WorkflowRunError::Journal(_))
    ));
    assert!(matches!(
        runs.close(CloseMode::DiscardUnfinished),
        Err(WorkflowRunError::Journal(_))
    ));
    assert_eq!(runs.snapshot().expect("open run").1, [start()]);
    assert!(matches!(
        idle.open(plan()),
        Err(WorkflowOpenError::Journal(_))
    ));
    assert!(idle.active().is_none());
    Ok(())
}

#[test]
fn a_record_that_does_not_replay_is_reported_without_its_contents() -> Result<(), Box<dyn Error>> {
    let tape = SessionTape::in_memory()?;
    opened(&tape, &JournaledRun::new(plan()))?;
    advanced(&tape, &finish())?;
    let Err(error) = ManualWorkflowRuns::of(tape.clone()) else {
        panic!("the step was finished before it started");
    };
    assert!(
        matches!(error, WorkflowJournalError::Invalid { seq } if seq == tape.head()?.0),
        "{error}"
    );
    Ok(())
}
