use std::{
    fs::{self, File},
    io::{self, Read, Write},
    path::Path,
};

use agentor_tools::{MutationError, Workspace, WriteMode};
use agentor_workflows::{
    OwnedWorkflowRun, RunTransition, StepId, StepOutcome, StepStatus, Workflow, WorkflowSpec,
};
use serde::{Deserialize, Serialize};
use thiserror::Error;

use super::journal::JournaledRun;

const FORMAT: &str = "agentor-workflow-run";
const VERSION: u32 = 1;
const MAX_BYTES: usize = 1024 * 1024;

#[derive(Debug, Error)]
pub enum SnapshotError {
    #[error("cannot read workflow run snapshot: {0}")]
    Read(#[source] io::Error),
    #[error("workflow run snapshot must be a regular file")]
    NotRegularFile,
    #[error("workflow run snapshot exceeds the 1 MiB limit")]
    TooLarge,
    #[error("invalid workflow run snapshot JSON at line {line}, column {column}")]
    InvalidJson { line: usize, column: usize },
    #[error("unrecognized workflow run snapshot format")]
    InvalidFormat,
    #[error("unsupported workflow run snapshot version {0}")]
    UnsupportedVersion(u32),
    #[error("invalid workflow graph in run snapshot")]
    InvalidGraph,
    #[error("invalid workflow transition at index {index}")]
    InvalidTransition { index: usize },
    #[error("step ID must be nonempty and contain no whitespace or control characters")]
    InvalidStepId,
    #[error("unknown step in workflow run snapshot")]
    UnknownStep,
    #[error("cannot encode workflow run snapshot")]
    Encode,
    #[error("workflow run snapshot destination already exists")]
    AlreadyExists,
    #[error("cannot publish workflow run snapshot: {0}")]
    Publish(#[source] MutationError),
}

/// Publishes a snapshot of a validated workflow with an empty journal, up to 1 MiB.
/// The output is relative to the workspace and an existing destination is never replaced.
pub fn initialize(
    workspace: &Workspace,
    output: &Path,
    workflow: &Workflow,
) -> Result<(), SnapshotError> {
    save(workspace, output, workflow.spec(), &[])
}

/// Counts and completion state from a fully validated journal.
#[derive(Debug, PartialEq, Eq)]
pub struct SnapshotSummary {
    pub step_count: usize,
    pub transition_count: usize,
    pub finished: bool,
}

/// Reads a snapshot of at most 1 MiB and validates its journal without executing steps.
/// A rejected transition is reported by its zero-based index alone.
pub fn inspect(path: &Path) -> Result<SnapshotSummary, SnapshotError> {
    let JournaledRun { run, transitions } = load_and_replay(path)?;
    Ok(SnapshotSummary {
        step_count: run.workflow().spec().steps.len(),
        transition_count: transitions.len(),
        finished: run.is_finished(),
    })
}

/// Reads a snapshot of at most 1 MiB and replays its journal without executing steps.
/// Returns ready step IDs in workflow declaration order.
pub fn ready(path: &Path) -> Result<Vec<StepId>, SnapshotError> {
    let run = replay(path)?;
    Ok(run.ready_steps().map(|step| step.id.clone()).collect())
}

/// The step's state without workflow or journal payloads.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SnapshotStepState {
    Pending,
    Ready,
    Running,
    Succeeded,
    Failed,
    Blocked,
}

/// Reads a snapshot of at most 1 MiB and replays its entire journal before looking
/// up the exact step ID. Does not execute steps or modify the snapshot.
pub fn step_status(path: &Path, id: &StepId) -> Result<SnapshotStepState, SnapshotError> {
    let run = replay(path)?;
    Ok(match run.status(id).ok_or(SnapshotError::UnknownStep)? {
        StepStatus::Pending => SnapshotStepState::Pending,
        StepStatus::Ready => SnapshotStepState::Ready,
        StepStatus::Running => SnapshotStepState::Running,
        StepStatus::Finished(StepOutcome::Succeeded(_)) => SnapshotStepState::Succeeded,
        StepStatus::Finished(StepOutcome::Failed { .. }) => SnapshotStepState::Failed,
        StepStatus::Blocked { .. } => SnapshotStepState::Blocked,
    })
}

/// Reads and validates a snapshot of at most 1 MiB, returning the restored run and its results.
/// A rejected transition is reported by its zero-based index alone. No steps are executed.
pub fn replay(path: &Path) -> Result<OwnedWorkflowRun<String>, SnapshotError> {
    Ok(load_and_replay(path)?.run)
}

/// A validated run and its original journal, both owned by this update.
pub struct SnapshotUpdate(JournaledRun);

impl SnapshotUpdate {
    /// Borrows the restored run for selecting a ready step and reading its dependencies.
    pub fn run(&self) -> &OwnedWorkflowRun<String> {
        &self.0.run
    }

    pub(crate) fn record(
        &mut self,
        transition: RunTransition<String>,
    ) -> Result<(), SnapshotError> {
        let index = self.0.transitions.len();
        self.0
            .apply(transition)
            .map_err(|_| SnapshotError::InvalidTransition { index })
    }

    pub(crate) fn publish(&self, workspace: &Workspace, path: &Path) -> Result<(), SnapshotError> {
        save(
            workspace,
            path,
            self.0.run.workflow().spec(),
            &self.0.transitions,
        )
    }

    /// Stop an accumulating run as soon as it can no longer be published.
    pub(crate) fn check_size(&self) -> Result<(), SnapshotError> {
        encode(self.0.run.workflow().spec(), &self.0.transitions).map(|_| ())
    }

    /// Consumes the update and publishes a new snapshot with one successful step appended.
    /// Both transitions must be accepted before writing. An existing path is never replaced.
    pub fn save_success(
        mut self,
        workspace: &Workspace,
        path: &Path,
        step: &StepId,
        result: String,
    ) -> Result<(), SnapshotError> {
        self.record(RunTransition::Start { step: step.clone() })?;
        self.record(RunTransition::Finish {
            step: step.clone(),
            outcome: StepOutcome::Succeeded(result),
        })?;
        self.publish(workspace, path)
    }
}

/// Reads and validates a snapshot of at most 1 MiB, retaining its journal for a later save.
pub fn load_for_update(path: &Path) -> Result<SnapshotUpdate, SnapshotError> {
    load_and_replay(path).map(SnapshotUpdate)
}

pub(super) fn load_and_replay(path: &Path) -> Result<JournaledRun, SnapshotError> {
    agentor_diagnostics::info!(event = "workflow_snapshot_load_started", path = %path.display());
    let (workflow, transitions) = load(path)
        .inspect_err(|error| agentor_diagnostics::warn!(event = "workflow_snapshot_load_failed", stage = "read", error = %error))?;
    let transition_count = transitions.len();
    JournaledRun::replay(workflow, transitions)
        .map_err(|error| SnapshotError::InvalidTransition { index: error.index })
        .inspect_err(|error| agentor_diagnostics::warn!(event = "workflow_snapshot_load_failed", stage = "replay", error = %error))
        .inspect(|_| agentor_diagnostics::info!(event = "workflow_snapshot_loaded", path = %path.display(), transition_count))
}

#[derive(Deserialize)]
struct Header {
    format: String,
    version: u32,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Snapshot<F, S, T> {
    format: F,
    version: u32,
    spec: S,
    transitions: T,
}

/// Writes a complete snapshot to a new path. An existing destination is never replaced.
/// Publication makes the complete file visible in one operation; on platforms that
/// publish via a hard link, cleanup of the staging name is a separate operation.
pub(super) fn save(
    workspace: &Workspace,
    path: &Path,
    spec: &WorkflowSpec,
    transitions: &[RunTransition<String>],
) -> Result<(), SnapshotError> {
    let bytes = encode(spec, transitions)?;
    let text = std::str::from_utf8(&bytes).map_err(|_| SnapshotError::Encode)?;
    workspace
        .write(path, text, WriteMode::Create)
        .map_err(|error| match error {
            MutationError::AlreadyExists => SnapshotError::AlreadyExists,
            error => SnapshotError::Publish(error),
        })
        .inspect(|()| agentor_diagnostics::info!(event = "workflow_snapshot_saved", path = %path.display(), bytes = bytes.len(), transition_count = transitions.len()))
}

fn encode(
    spec: &WorkflowSpec,
    transitions: &[RunTransition<String>],
) -> Result<Vec<u8>, SnapshotError> {
    let snapshot = Snapshot {
        format: FORMAT,
        version: VERSION,
        spec,
        transitions,
    };
    let mut bytes = BoundedJson(Vec::new());
    serde_json::to_writer(&mut bytes, &snapshot).map_err(|error| match error.io_error_kind() {
        Some(io::ErrorKind::FileTooLarge) => SnapshotError::TooLarge,
        _ => SnapshotError::Encode,
    })?;

    Ok(bytes.0)
}

/// Reads a bounded JSON snapshot, validates its graph and returns the journal for replay.
/// This function does not replay transitions or execute any workflow steps.
fn load(path: &Path) -> Result<(Workflow, Vec<RunTransition<String>>), SnapshotError> {
    // The path check avoids opening non-file inputs unless the path changes before
    // open. The handle check prevents reading from a non-regular open handle.
    if !fs::symlink_metadata(path)
        .map_err(SnapshotError::Read)?
        .is_file()
    {
        return Err(SnapshotError::NotRegularFile);
    }
    let file = File::open(path).map_err(SnapshotError::Read)?;
    let metadata = file.metadata().map_err(SnapshotError::Read)?;
    if !metadata.is_file() {
        return Err(SnapshotError::NotRegularFile);
    }
    if metadata.len() > MAX_BYTES as u64 {
        return Err(SnapshotError::TooLarge);
    }
    let mut bytes = Vec::new();
    file.take(MAX_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(SnapshotError::Read)?;
    if bytes.len() > MAX_BYTES {
        return Err(SnapshotError::TooLarge);
    }

    if !bytes.trim_ascii_start().starts_with(b"{") {
        return Err(SnapshotError::InvalidFormat);
    }
    // Read the version before interpreting a potentially different payload schema.
    let header: Header = serde_json::from_slice(&bytes).map_err(invalid_json)?;
    if header.format != FORMAT {
        return Err(SnapshotError::InvalidFormat);
    }
    if header.version != VERSION {
        return Err(SnapshotError::UnsupportedVersion(header.version));
    }
    let snapshot: Snapshot<String, WorkflowSpec, Vec<RunTransition<String>>> =
        serde_json::from_slice(&bytes).map_err(invalid_json)?;
    let workflow = Workflow::new(snapshot.spec).map_err(|_| SnapshotError::InvalidGraph)?;
    Ok((workflow, snapshot.transitions))
}

fn invalid_json(error: serde_json::Error) -> SnapshotError {
    // Serde may include offending strings in the error; retain only the position.
    SnapshotError::InvalidJson {
        line: error.line(),
        column: error.column(),
    }
}

struct BoundedJson(Vec<u8>);

impl Write for BoundedJson {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if bytes.len() > MAX_BYTES - self.0.len() {
            return Err(io::ErrorKind::FileTooLarge.into());
        }
        self.0.write(bytes)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::{error::Error, sync::Barrier, thread};

    use serde_json::json;

    use super::*;

    fn save(
        path: &Path,
        spec: &WorkflowSpec,
        transitions: &[RunTransition<String>],
    ) -> Result<(), SnapshotError> {
        let workspace = Workspace::new(path.parent().unwrap()).map_err(SnapshotError::Read)?;
        super::save(
            &workspace,
            Path::new(path.file_name().unwrap()),
            spec,
            transitions,
        )
    }

    fn spec() -> Result<WorkflowSpec, Box<dyn Error>> {
        let workflow = Workflow::from_toml(
            r#"
[workflow]
name = "manual"
[[steps]]
id = "review"
agent = "reviewer"
prompt = "Проверить результат"
depends_on = ["build"]
[[steps]]
id = "build"
agent = "developer"
prompt = "Подготовить результат"
"#,
        )?;
        Ok(workflow.spec().clone())
    }

    #[test]
    fn round_trips_graph_and_ordered_journal() -> Result<(), Box<dyn Error>> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("manual run.json");
        let spec = spec()?;
        let build = StepId::new("build")?;
        let review = StepId::new("review")?;
        let transitions = vec![
            RunTransition::Start {
                step: build.clone(),
            },
            RunTransition::Finish {
                step: build,
                outcome: StepOutcome::Succeeded("output\n☃".to_owned()),
            },
            RunTransition::Start {
                step: review.clone(),
            },
            RunTransition::Finish {
                step: review,
                outcome: StepOutcome::Failed {
                    reason: "failure".to_owned(),
                    partial: Some("partial".to_owned()),
                },
            },
        ];

        save(&path, &spec, &transitions)?;
        let (loaded_workflow, journal) = load(&path)?;
        assert_eq!(loaded_workflow.spec(), &spec);
        assert_eq!(journal, transitions);
        let bytes = fs::read(&path)?;
        assert_eq!(
            inspect(&path)?,
            SnapshotSummary {
                step_count: 2,
                transition_count: 4,
                finished: true
            }
        );
        assert!(ready(&path)?.is_empty());
        assert_eq!(fs::read(&path)?, bytes);
        assert_eq!(fs::read_dir(directory.path())?.count(), 1);
        Ok(())
    }

    #[test]
    fn inspect_accepts_an_unfinished_run() -> Result<(), Box<dyn Error>> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("running.json");
        let transitions = [RunTransition::Start {
            step: StepId::new("build")?,
        }];
        save(&path, &spec()?, &transitions)?;
        assert_eq!(
            inspect(&path)?,
            SnapshotSummary {
                step_count: 2,
                transition_count: 1,
                finished: false
            }
        );
        assert!(ready(&path)?.is_empty());
        Ok(())
    }

    #[test]
    fn ready_reports_only_ready_ids_in_declaration_order() -> Result<(), Box<dyn Error>> {
        let directory = tempfile::tempdir()?;
        let workspace = Workspace::new(directory.path())?;
        let initial_name = Path::new("initial.json");
        let initial_path = directory.path().join(initial_name);
        let progressed_path = directory.path().join("progressed.json");
        let failed_path = directory.path().join("failed.json");
        let mut spec = spec()?;
        let mut independent = spec.steps[1].clone();
        independent.id = StepId::new("aaa")?;
        spec.steps.push(independent);
        let build = StepId::new("build")?;
        let start = RunTransition::Start {
            step: build.clone(),
        };

        initialize(&workspace, initial_name, &Workflow::new(spec.clone())?)?;
        save(
            &progressed_path,
            &spec,
            &[
                start.clone(),
                RunTransition::Finish {
                    step: build.clone(),
                    outcome: StepOutcome::Succeeded("private result".to_owned()),
                },
            ],
        )?;
        save(
            &failed_path,
            &spec,
            &[
                start,
                RunTransition::Finish {
                    step: build,
                    outcome: StepOutcome::Failed {
                        reason: "private failure".to_owned(),
                        partial: Some("private partial result".to_owned()),
                    },
                },
            ],
        )?;

        let bytes = fs::read(&progressed_path)?;
        assert_eq!(load(&initial_path)?.0.spec(), &spec);
        assert_eq!(
            inspect(&initial_path)?,
            SnapshotSummary {
                step_count: 3,
                transition_count: 0,
                finished: false
            }
        );
        assert_eq!(
            ready(&initial_path)?,
            [StepId::new("build")?, StepId::new("aaa")?]
        );
        assert_eq!(
            ready(&progressed_path)?,
            [StepId::new("review")?, StepId::new("aaa")?]
        );
        assert_eq!(ready(&failed_path)?, [StepId::new("aaa")?]);
        let run = replay(&progressed_path)?;
        let review = StepId::new("review")?;
        let step = run.ready_step(&review)?;
        assert_eq!(step.step.id, review);
        let [(dependency, result)] = step.dependency_results.as_slice() else {
            panic!("expected one restored dependency result");
        };
        assert_eq!(dependency.as_str(), "build");
        assert_eq!(result.as_str(), "private result");
        assert_eq!(fs::read(&progressed_path)?, bytes);
        assert_eq!(fs::read_dir(directory.path())?.count(), 3);
        Ok(())
    }

    #[test]
    fn step_status_reports_only_the_exact_id_and_status() -> Result<(), Box<dyn Error>> {
        use SnapshotStepState::{Blocked, Failed, Pending, Ready, Running, Succeeded};

        let directory = tempfile::tempdir()?;
        let mut spec = spec()?;
        spec.steps[0].id = StepId::new("review\"step")?;
        let build = StepId::new("build")?;
        let start = RunTransition::Start {
            step: build.clone(),
        };
        let success = RunTransition::Finish {
            step: build.clone(),
            outcome: StepOutcome::Succeeded("private result".to_owned()),
        };
        let failure = RunTransition::Finish {
            step: build,
            outcome: StepOutcome::Failed {
                reason: "private reason".to_owned(),
                partial: Some("private partial result".to_owned()),
            },
        };
        for (name, transitions, build_status, review_status) in [
            ("initial", vec![], Ready, Pending),
            ("running", vec![start.clone()], Running, Pending),
            ("succeeded", vec![start.clone(), success], Succeeded, Ready),
            ("failed", vec![start, failure], Failed, Blocked),
        ] {
            let path = directory.path().join(name);
            save(&path, &spec, &transitions)?;
            let bytes = fs::read(&path)?;
            for (id, expected) in [("build", build_status), ("review\"step", review_status)] {
                let status = step_status(&path, &StepId::new(id)?)?;
                assert_eq!(status, expected);
                assert!(!format!("{status:?}").contains("private"));
            }
            assert_eq!(fs::read(&path)?, bytes);
        }
        assert_eq!(fs::read_dir(directory.path())?.count(), 4);
        Ok(())
    }

    #[test]
    fn step_status_errors_do_not_echo_the_requested_id() -> Result<(), Box<dyn Error>> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("initial.json");
        save(&path, &spec()?, &[])?;

        for id in ["Build", "buil", "private-id"] {
            let error = step_status(&path, &StepId::new(id)?).unwrap_err();
            assert!(matches!(error, SnapshotError::UnknownStep));
            assert_eq!(error.to_string(), "unknown step in workflow run snapshot");
            assert_eq!(format!("{error:?}"), "UnknownStep");
            assert!(error.source().is_none());
        }
        Ok(())
    }

    #[test]
    fn replay_reports_only_the_first_rejected_transition_index() -> Result<(), Box<dyn Error>> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("invalid journal.json");
        let transitions = [
            RunTransition::Start {
                step: StepId::new("build")?,
            },
            RunTransition::Finish {
                step: StepId::new("private-step-id")?,
                outcome: StepOutcome::Succeeded("private result".to_owned()),
            },
            RunTransition::Start {
                step: StepId::new("review")?,
            },
        ];
        save(&path, &spec()?, &transitions)?;
        for result in [
            inspect(&path).map(drop),
            ready(&path).map(drop),
            step_status(&path, &StepId::new("build")?).map(drop),
            replay(&path).map(drop),
            load_for_update(&path).map(drop),
        ] {
            let Err(error @ SnapshotError::InvalidTransition { index: 1 }) = result else {
                panic!("expected a rejected transition at index 1");
            };
            assert_eq!(error.to_string(), "invalid workflow transition at index 1");
            assert!(!format!("{error:?}").contains("private"));
            assert!(error.source().is_none());
        }
        Ok(())
    }

    #[test]
    fn save_success_preserves_source_and_journal_and_unlocks_dependency()
    -> Result<(), Box<dyn Error>> {
        let directory = tempfile::tempdir()?;
        let workspace = Workspace::new(directory.path())?;
        let source = directory.path().join("source.json");
        let destination = Path::new("next.json");
        let mut spec = spec()?;
        let build = StepId::new("build")?;
        let review = StepId::new("review")?;
        let publish = StepId::new("publish")?;
        let mut publish_spec = spec.steps[0].clone();
        publish_spec.id = publish.clone();
        publish_spec.depends_on = vec![review.clone()];
        spec.steps.push(publish_spec);
        let mut journal = vec![
            RunTransition::Start {
                step: build.clone(),
            },
            RunTransition::Finish {
                step: build.clone(),
                outcome: StepOutcome::Succeeded("built".to_owned()),
            },
        ];
        save(&source, &spec, &journal)?;
        let original = fs::read(&source)?;

        let update = load_for_update(&source)?;
        assert_eq!(
            update.run().ready_step(&review)?.dependency_results,
            [(&build, &"built".to_owned())]
        );
        assert!(update.run().ready_step(&publish).is_err());
        let result = "reviewed\n☃".to_owned();
        update.save_success(&workspace, destination, &review, result.clone())?;

        let destination = directory.path().join(destination);
        journal.extend([
            RunTransition::Start {
                step: review.clone(),
            },
            RunTransition::Finish {
                step: review.clone(),
                outcome: StepOutcome::Succeeded(result.clone()),
            },
        ]);
        let (workflow, transitions) = load(&destination)?;
        assert_eq!(workflow.spec(), &spec);
        assert_eq!(transitions, journal);
        assert_eq!(
            replay(&destination)?
                .ready_step(&publish)?
                .dependency_results,
            [(&review, &result)]
        );
        assert_eq!(fs::read(&source)?, original);
        Ok(())
    }

    #[test]
    fn save_success_rejects_steps_that_are_not_ready() -> Result<(), Box<dyn Error>> {
        let directory = tempfile::tempdir()?;
        let workspace = Workspace::new(directory.path())?;
        let source = directory.path().join("source.json");
        let destination = Path::new("next.json");
        let build = StepId::new("build")?;
        save(
            &source,
            &spec()?,
            &[RunTransition::Start {
                step: build.clone(),
            }],
        )?;
        let original = fs::read(&source)?;

        for step in [build, StepId::new("review")?, StepId::new("private-step")?] {
            let error = load_for_update(&source)?
                .save_success(&workspace, destination, &step, "private result".to_owned())
                .expect_err("expected rejected start transition");
            assert!(matches!(
                error,
                SnapshotError::InvalidTransition { index: 1 }
            ));
            assert_eq!(error.to_string(), "invalid workflow transition at index 1");
            assert!(!format!("{error:?}").contains("private"));
            assert!(error.source().is_none());
        }
        assert_eq!(fs::read(&source)?, original);
        assert_eq!(fs::read_dir(directory.path())?.count(), 1);
        Ok(())
    }

    #[test]
    fn save_success_does_not_replace_existing_files() -> Result<(), Box<dyn Error>> {
        let directory = tempfile::tempdir()?;
        let workspace = Workspace::new(directory.path())?;
        let source_name = Path::new("source.json");
        let source = directory.path().join(source_name);
        let existing_name = Path::new("existing.json");
        let existing = directory.path().join(existing_name);
        let build = StepId::new("build")?;
        save(&source, &spec()?, &[])?;
        let original = fs::read(&source)?;
        fs::write(&existing, b"keep these exact bytes")?;

        for target in [source_name, existing_name] {
            assert!(matches!(
                load_for_update(&source)?.save_success(&workspace, target, &build, String::new()),
                Err(SnapshotError::AlreadyExists)
            ));
        }
        assert_eq!(fs::read(&source)?, original);
        assert_eq!(fs::read(&existing)?, b"keep these exact bytes");
        assert_eq!(fs::read_dir(directory.path())?.count(), 2);
        Ok(())
    }

    #[test]
    fn initialize_preserves_existing_target_and_cleans_up_stage() -> Result<(), Box<dyn Error>> {
        let directory = tempfile::tempdir()?;
        let workspace = Workspace::new(directory.path())?;
        let name = Path::new("existing.json");
        let path = directory.path().join(name);
        fs::write(&path, b"keep these exact bytes")?;

        assert!(matches!(
            initialize(&workspace, name, &Workflow::new(spec()?)?),
            Err(SnapshotError::AlreadyExists)
        ));
        assert_eq!(fs::read(&path)?, b"keep these exact bytes");
        assert_eq!(fs::read_dir(directory.path())?.count(), 1);
        Ok(())
    }

    #[test]
    fn concurrent_saves_publish_only_one_snapshot() -> Result<(), Box<dyn Error>> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("race.json");
        let mut first = spec()?;
        let mut second = spec()?;
        first.workflow.name = "first".to_owned();
        second.workflow.name = "second".to_owned();
        let start = Barrier::new(2);
        let (first_result, second_result) = thread::scope(|scope| {
            let first_save = scope.spawn(|| {
                start.wait();
                save(&path, &first, &[])
            });
            start.wait();
            let second_result = save(&path, &second, &[]);
            let first_result = first_save
                .join()
                .unwrap_or_else(|_| panic!("save thread panicked"));
            (first_result, second_result)
        });
        let winner = match (first_result, second_result) {
            (Ok(()), Err(SnapshotError::AlreadyExists)) => first,
            (Err(SnapshotError::AlreadyExists), Ok(())) => second,
            results => panic!("expected exactly one successful save, got {results:?}"),
        };
        assert_eq!(load(&path)?.0.spec(), &winner);
        assert_eq!(fs::read_dir(directory.path())?.count(), 1);
        Ok(())
    }

    #[test]
    fn write_and_read_limit_counts_encoded_bytes() -> Result<(), Box<dyn Error>> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("snapshot.json");
        let over_limit = directory.path().join("over limit.json");
        let mut spec = spec()?;
        spec.steps[0].prompt.clear();
        save(&path, &spec, &[])?;
        let overhead = fs::read(&path)?.len();
        fs::remove_file(&path)?;

        let budget = MAX_BYTES - overhead;
        spec.steps[0].prompt = "\n".repeat(budget / 2);
        if budget % 2 == 1 {
            spec.steps[0].prompt.push('x');
        }
        save(&path, &spec, &[])?;
        let mut bytes = fs::read(&path)?;
        assert_eq!(bytes.len(), MAX_BYTES);
        assert_eq!(load(&path)?.0.spec(), &spec);
        let workspace = Workspace::new(directory.path())?;
        assert!(matches!(
            load_for_update(&path)?.save_success(
                &workspace,
                Path::new("next.json"),
                &StepId::new("build")?,
                String::new(),
            ),
            Err(SnapshotError::TooLarge)
        ));

        spec.steps[0].prompt.push('x');
        assert!(matches!(
            save(&over_limit, &spec, &[]),
            Err(SnapshotError::TooLarge)
        ));
        assert_eq!(fs::read_dir(directory.path())?.count(), 1);
        bytes.push(b' ');
        fs::write(&path, bytes)?;
        assert!(matches!(inspect(&path), Err(SnapshotError::TooLarge)));
        assert!(matches!(ready(&path), Err(SnapshotError::TooLarge)));
        assert!(matches!(
            step_status(&path, &StepId::new("build")?),
            Err(SnapshotError::TooLarge)
        ));
        assert!(matches!(replay(&path), Err(SnapshotError::TooLarge)));
        assert!(matches!(
            load_for_update(&path),
            Err(SnapshotError::TooLarge)
        ));
        Ok(())
    }

    #[test]
    fn rejects_wrong_format_unsupported_version_and_nonfiles() -> Result<(), Box<dyn Error>> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("snapshot.json");
        assert!(matches!(
            load(directory.path()),
            Err(SnapshotError::NotRegularFile)
        ));
        fs::write(&path, br#"{"format":"another-file-format","version":1}"#)?;
        assert!(matches!(load(&path), Err(SnapshotError::InvalidFormat)));
        fs::write(&path, br#"["agentor-workflow-run",1,{},[]]"#)?;
        assert!(matches!(load(&path), Err(SnapshotError::InvalidFormat)));
        fs::write(
            &path,
            br#"{"format":"agentor-workflow-run","version":2,"future_shape":{}}"#,
        )?;
        assert!(matches!(
            load(&path),
            Err(SnapshotError::UnsupportedVersion(2))
        ));
        Ok(())
    }

    #[test]
    fn invalid_json_and_graph_diagnostics_omit_values() -> Result<(), Box<dyn Error>> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("snapshot.json");
        let mut spec = spec()?;
        let mut bad_json = json!({
            "format": FORMAT,
            "version": VERSION,
            "spec": spec,
            "transitions": []
        });
        bad_json["spec"]["steps"][0]["prompt"] = json!(["private value"]);
        bad_json["spec"]["steps"][0]["id"] = json!("private value");
        fs::write(&path, serde_json::to_vec(&bad_json)?)?;
        let Err(error @ SnapshotError::InvalidJson { .. }) = load(&path) else {
            panic!("expected invalid snapshot JSON");
        };
        assert!(!format!("{error} {error:?}").contains("private value"));
        assert!(error.source().is_none());

        fs::remove_file(&path)?;
        spec.steps[0].depends_on = vec![StepId::new("sensitive-reference")?];
        save(&path, &spec, &[])?;
        let Err(error @ SnapshotError::InvalidGraph) = load(&path) else {
            panic!("expected invalid snapshot graph");
        };
        assert!(!format!("{error} {error:?}").contains("sensitive-reference"));
        assert!(error.source().is_none());
        Ok(())
    }
}
