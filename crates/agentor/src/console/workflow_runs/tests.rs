use std::{error::Error, fs};

use super::*;
use agentor_runtime::{
    Workspace,
    workflow::{
        ManualWorkflowRuns as WorkflowRuns, RunError, RunReplayError, Workflow,
        WorkflowAlreadyOpen, WorkflowRestoreError,
    },
};

#[tokio::test]
async fn session_releases_workflow_before_rendering_and_checks_live_policy()
-> Result<(), Box<dyn Error>> {
    use crate::console::tests::{NoModel, handle_fixture};
    use agentor_core::Session;
    use agentor_runtime::PermissionMode;
    use std::sync::Arc;

    struct InspectDuringWrite(SessionHandle);
    impl Write for InspectDuringWrite {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.0
                .workflow_command(WorkflowCommand::Ready)
                .map_err(io::Error::other)?;
            Ok(bytes.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    let dir = tempfile::tempdir()?;
    let workspace = Workspace::new(dir.path())?;
    fs::write(
        dir.path().join("plan.toml"),
        "steps = []\n[workflow]\nname='plan'",
    )?;
    let session = handle_fixture(
        Session::new("fixture".into(), String::new(), vec![]),
        Arc::new(NoModel),
        &workspace,
    );
    handle(
        &session,
        "open plan.toml",
        &mut InspectDuringWrite(session.clone()),
    )?;
    let mut output = Vec::new();
    handle(&session, "save run.json", &mut output)?;
    assert!(String::from_utf8(output)?.contains("requires project write permission"));
    assert!(!dir.path().join("run.json").exists());
    session.set_permission_mode(PermissionMode::ReadWrite)?;
    handle(
        &session,
        "save run.json",
        &mut InspectDuringWrite(session.clone()),
    )?;
    assert!(dir.path().join("run.json").is_file());
    Ok(())
}

#[test]
fn manual_run_tracks_dag_in_declaration_order() -> Result<(), Box<dyn Error>> {
    let mut runs = WorkflowRuns::default();
    assert!(command(&mut runs, "show")?.contains("No manual workflow run"));
    assert!(command(&mut runs, "ready")?.contains("No manual workflow run"));
    assert!(
        command_at(&mut runs, "step build", Path::new("."))?.contains("No manual workflow run")
    );

    let definition = Workflow::from_toml(
        r#"
[workflow]
name = "manual"
[[steps]]
id = "finalize"
agent = "developer"
prompt = "private prompt"
depends_on = ["review"]
[[steps]]
id = "review"
agent = "developer"
prompt = "private prompt"
depends_on = ["build"]
[[steps]]
id = "build"
agent = "developer"
prompt = "private prompt"
[[steps]]
id = "independent"
agent = "developer"
prompt = "private prompt"
"#,
    )?;
    runs.open(definition)?;
    assert!(runs.snapshot().expect("manual run is open").1.is_empty());
    assert_eq!(
        command(&mut runs, "show")?,
        "  Workflow · \"manual\"\n  finalize: Pending\n  review: Pending\n  build: Ready\n  independent: Ready\n"
    );
    assert_eq!(
        command_at(&mut runs, "ready", Path::new("."))?,
        "  build\n  independent\n"
    );
    assert_eq!(
        command(&mut runs, "step finalize")?,
        "  finalize: Pending\n"
    );
    assert_eq!(
        command_at(&mut runs, "step build", Path::new("."))?,
        "  build: Ready\n"
    );
    assert!(command(&mut runs, "step Build")?.contains("unknown step: Build"));
    assert!(command(&mut runs, "step")?.contains(USAGE));
    assert!(command(&mut runs, "step build extra")?.contains(USAGE));
    assert!(command(&mut runs, "ready build")?.contains(USAGE));
    assert!(command(&mut runs, "start review")?.contains("step is not ready: review"));
    assert!(command(&mut runs, "success build prepared files")?.contains("step is not running"));
    assert!(command(&mut runs, "start Build")?.contains("unknown step: Build"));
    assert!(command(&mut runs, "start build extra")?.contains(USAGE));

    assert_eq!(command(&mut runs, "start build")?, "  build: Running\n");
    assert_eq!(command(&mut runs, "step build")?, "  build: Running\n");
    assert_eq!(command(&mut runs, "ready")?, "  independent\n");
    assert!(command(&mut runs, "show")?.contains("build: Running"));
    assert!(command(&mut runs, "success build ")?.contains(USAGE));
    assert_eq!(
        command(&mut runs, "success build prepared  files")?,
        "  build: Succeeded\n"
    );
    assert!(command(&mut runs, "show")?.contains("review: Ready"));
    assert_eq!(command(&mut runs, "ready")?, "  review\n  independent\n");
    assert!(command(&mut runs, "failure build duplicate")?.contains("step is not running"));

    assert_eq!(command(&mut runs, "start review")?, "  review: Running\n");
    assert!(command(&mut runs, "failure review")?.contains(USAGE));
    assert_eq!(
        command(&mut runs, "failure review requirements unmet")?,
        "  review: Failed\n"
    );
    assert!(command(&mut runs, "start finalize")?.contains("step is not ready: finalize"));
    assert_eq!(command(&mut runs, "ready")?, "  independent\n");
    let view = command(&mut runs, "")?;
    assert_eq!(
        view,
        "  Workflow · \"manual\"\n  finalize: Blocked by review\n  review: Failed: requirements unmet\n  build: Succeeded: prepared  files\n  independent: Ready\n"
    );
    assert_eq!(
        command(&mut runs, "step finalize")?,
        "  finalize: Blocked by review\n"
    );
    assert_eq!(
        command(&mut runs, "step review")?,
        "  review: Failed: requirements unmet\n"
    );
    assert_eq!(
        command(&mut runs, "step build")?,
        "  build: Succeeded: prepared  files\n"
    );
    let alternative = Workflow::from_toml("steps = []\n[workflow]\nname = 'alternate'")?;
    assert!(matches!(runs.open(alternative), Err(WorkflowAlreadyOpen)));
    assert!(command(&mut runs, "close")?.contains("is unfinished"));
    assert!(command(&mut runs, "close --discard extra")?.contains(USAGE));
    assert_eq!(command(&mut runs, "show")?, view);

    let (spec, transitions) = runs.snapshot().expect("manual run is open");
    let build = StepId::new("build")?;
    let review = StepId::new("review")?;
    assert_eq!(
        transitions,
        [
            RunTransition::Start {
                step: build.clone(),
            },
            RunTransition::Finish {
                step: build,
                outcome: StepOutcome::Succeeded("prepared  files".to_owned()),
            },
            RunTransition::Start {
                step: review.clone(),
            },
            RunTransition::Finish {
                step: review,
                outcome: StepOutcome::Failed {
                    reason: "requirements unmet".to_owned(),
                    partial: None,
                },
            },
        ]
    );
    let mut restored = WorkflowRuns::default();
    restored.restore(Workflow::new(spec.clone())?, transitions.to_vec())?;
    assert_eq!(restored.snapshot(), Some((spec, transitions)));
    assert_eq!(command(&mut restored, "show")?, view);
    assert_eq!(command(&mut restored, "ready")?, "  independent\n");

    command(&mut runs, "start independent")?;
    assert_eq!(command(&mut runs, "ready")?, "  No ready steps.\n");
    command(&mut runs, "success independent handled")?;
    assert_eq!(command(&mut runs, "ready")?, "  No ready steps.\n");
    assert_eq!(
        command(&mut runs, "close")?,
        "  Manual workflow run closed.\n"
    );
    assert!(runs.snapshot().is_none());
    assert!(command(&mut runs, "close")?.contains("No manual workflow run"));
    Ok(())
}

#[test]
fn closes_and_loads_a_different_workflow() -> Result<(), Box<dyn Error>> {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    fs::write(
        root.join("first.toml"),
        "[workflow]\nname = 'first'\n[[steps]]\nid = 'build'\nagent = 'dev'\nprompt = ''",
    )?;
    fs::write(
        root.join("second workflow.toml"),
        "steps = []\n[workflow]\nname = 'second'",
    )?;
    let mut runs = WorkflowRuns::default();
    assert_eq!(
        command_at(&mut runs, "open first.toml", root)?,
        "  Manual workflow run opened.\n"
    );
    command(&mut runs, "start build")?;
    assert!(command(&mut runs, "close")?.contains("is unfinished"));
    assert!(command_at(&mut runs, "open second workflow.toml", root)?.contains("already open"));
    assert!(command(&mut runs, "show")?.contains("build: Running"));
    assert_eq!(
        command(&mut runs, "close --discard")?,
        "  Manual workflow run discarded.\n"
    );
    assert!(command(&mut runs, "show")?.contains("No manual workflow run"));
    assert!(command_at(&mut runs, "open missing.toml", root)?.contains("missing.toml"));
    assert!(command(&mut runs, "show")?.contains("No manual workflow run"));
    assert_eq!(
        command_at(&mut runs, "open second workflow.toml", root)?,
        "  Manual workflow run opened.\n"
    );
    assert_eq!(command(&mut runs, "show")?, "  Workflow · \"second\"\n");
    assert_eq!(
        command(&mut runs, "close")?,
        "  Manual workflow run closed.\n"
    );
    assert_eq!(
        command_at(&mut runs, "open first.toml", root)?,
        "  Manual workflow run opened.\n"
    );
    assert!(command(&mut runs, "show")?.contains("build: Ready"));
    Ok(())
}

#[test]
fn a_failed_acknowledgement_keeps_the_recorded_transition() -> Result<(), Box<dyn Error>> {
    let workflow = Workflow::from_toml(
        "[workflow]\nname = 'manual'\n[[steps]]\nid = 'build'\nagent = 'dev'\nprompt = ''",
    )?;
    let mut runs = WorkflowRuns::default();
    runs.open(workflow)?;
    assert_eq!(
        render_command(
            &mut runs,
            "start build",
            &mut io::Cursor::new(&mut [] as &mut [u8])
        )
        .map_err(|error| error.kind()),
        Err(io::ErrorKind::WriteZero)
    );
    assert!(command(&mut runs, "show")?.contains("build: Running"));
    let (spec, transitions) = runs.snapshot().expect("manual run is open");
    let start = RunTransition::Start {
        step: StepId::new("build")?,
    };
    assert_eq!(transitions, [start]);
    let mut restored = WorkflowRuns::default();
    restored.restore(Workflow::new(spec.clone())?, transitions.to_vec())?;
    assert!(command(&mut restored, "show")?.contains("build: Running"));
    assert_eq!(
        render_command(
            &mut restored,
            "success build done",
            &mut io::Cursor::new(&mut [] as &mut [u8])
        )
        .map_err(|error| error.kind()),
        Err(io::ErrorKind::WriteZero)
    );
    assert!(command(&mut restored, "show")?.contains("build: Succeeded: done"));
    assert_eq!(
        restored.snapshot().expect("restored run is open").1,
        [
            transitions[0].clone(),
            RunTransition::Finish {
                step: StepId::new("build")?,
                outcome: StepOutcome::Succeeded("done".to_owned()),
            },
        ]
    );
    assert_eq!(
        render_command(
            &mut runs,
            "close --discard",
            &mut io::Cursor::new(&mut [] as &mut [u8])
        )
        .map_err(|error| error.kind()),
        Err(io::ErrorKind::WriteZero)
    );
    assert!(runs.snapshot().is_none());
    assert!(command(&mut runs, "show")?.contains("No manual workflow run"));
    Ok(())
}

#[test]
fn restore_keeps_existing_run_and_rejects_invalid_journal_atomically() -> Result<(), Box<dyn Error>>
{
    const DEFINITION: &str =
        "[workflow]\nname = 'manual'\n[[steps]]\nid = 'build'\nagent = 'dev'\nprompt = ''";
    let workflow = Workflow::from_toml(DEFINITION)?;
    let step = StepId::new("build")?;
    let start = RunTransition::Start { step: step.clone() };
    let invalid = vec![start.clone(), start.clone()];
    let mut runs = WorkflowRuns::default();
    assert!(matches!(
        runs.restore(Workflow::from_toml(DEFINITION)?, invalid.clone()),
        Err(WorkflowRestoreError::Replay(RunReplayError {
            index: 1,
            source: RunError::NotReady(ref id),
        })) if id == &step
    ));
    assert!(runs.snapshot().is_none());
    runs.restore(workflow, vec![start.clone()])?;
    assert!(matches!(
        runs.restore(Workflow::from_toml(DEFINITION)?, invalid),
        Err(WorkflowRestoreError::AlreadyOpen(_))
    ));
    assert_eq!(runs.snapshot().expect("manual run remains open").1, [start]);
    assert!(command(&mut runs, "show")?.contains("build: Running"));
    Ok(())
}

fn command(runs: &mut WorkflowRuns, argument: &str) -> Result<String, Box<dyn Error>> {
    command_at(runs, argument, Path::new("."))
}

fn render_command(
    runs: &mut WorkflowRuns,
    argument: &str,
    output: &mut impl Write,
) -> io::Result<()> {
    let workspace = Workspace::new(Path::new("."))?;
    dispatch(argument, output, |command| {
        runs.execute(command, &workspace, agentor_runtime::read_only_policy())
    })
}

fn command_at(
    runs: &mut WorkflowRuns,
    argument: &str,
    root: &Path,
) -> Result<String, Box<dyn Error>> {
    let mut output = Vec::new();
    let workspace = Workspace::new(root)?;
    dispatch(argument, &mut output, |command| {
        runs.execute(command, &workspace, agentor_runtime::read_only_policy())
    })?;
    Ok(String::from_utf8(output)?)
}
