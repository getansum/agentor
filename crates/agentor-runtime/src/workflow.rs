//! Manual workflow runs and versioned snapshots. No steps are executed here.

use std::path::Path;

use agentor_core::{PermissionAction, PermissionDecision, PermissionPolicy};
use agentor_tools::Workspace;
pub use agentor_workflows::{
    OwnedWorkflowRun, RunError, RunReplayError, RunTransition, StepId, StepOutcome, StepStatus,
    Workflow, WorkflowSpec,
};
use thiserror::Error;

pub use crate::workflow_check::WorkflowCheckError;
use crate::workflow_check::load_workflow;
use crate::{RuntimeError, SessionHandle};

pub mod snapshot;

#[derive(Debug, Error)]
#[error("a manual workflow run is already open")]
pub struct WorkflowAlreadyOpen;

#[derive(Debug, Error)]
pub enum WorkflowOpenError {
    #[error(transparent)]
    AlreadyOpen(#[from] WorkflowAlreadyOpen),
    #[error(transparent)]
    Check(#[from] WorkflowCheckError),
}

#[derive(Debug, Error)]
pub enum WorkflowRestoreError {
    #[error(transparent)]
    AlreadyOpen(#[from] WorkflowAlreadyOpen),
    #[error(transparent)]
    Replay(#[from] RunReplayError),
}

#[derive(Debug, Error)]
pub enum WorkflowLoadError {
    #[error(transparent)]
    AlreadyOpen(#[from] WorkflowAlreadyOpen),
    #[error(transparent)]
    Snapshot(#[from] snapshot::SnapshotError),
}

#[derive(Debug, Error)]
pub enum WorkflowRunError {
    #[error("no manual workflow run")]
    NoRun,
    #[error("the manual workflow run is unfinished")]
    Unfinished,
    #[error("saving a workflow run requires project write permission")]
    WriteDenied,
    #[error(transparent)]
    Transition(#[from] RunError),
    #[error(transparent)]
    Snapshot(#[from] snapshot::SnapshotError),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CloseMode {
    FinishedOnly,
    DiscardUnfinished,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CloseOutcome {
    Finished,
    Discarded,
}

/// Synchronous manual operations. Reads resolve relative paths against the
/// session workspace; saves require a new workspace-relative destination.
pub enum WorkflowCommand<'a> {
    Open(&'a Path),
    Load(&'a Path),
    Save(&'a Path),
    Show,
    Ready,
    Step(StepId),
    Apply(RunTransition<String>),
    Close(CloseMode),
}

/// Owned view in declaration order. No graph prompts or session locks escape.
#[derive(Debug)]
pub enum WorkflowResponse {
    Opened,
    Loaded,
    Saved,
    Overview {
        name: String,
        steps: Vec<(StepId, StepStatus<String>)>,
    },
    Ready(Vec<StepId>),
    Step(StepId, StepStatus<String>),
    Applied(StepId, snapshot::SnapshotStepState),
    Closed(CloseOutcome),
}

#[derive(Debug, Error)]
pub enum WorkflowCommandError {
    #[error(transparent)]
    Session(#[from] RuntimeError),
    #[error(transparent)]
    Open(#[from] WorkflowOpenError),
    #[error(transparent)]
    Load(#[from] WorkflowLoadError),
    #[error(transparent)]
    Run(#[from] WorkflowRunError),
}

impl SessionHandle {
    /// Executes one command against this session's journal with its current
    /// workspace and policy. A busy session rejects the command without changes.
    pub fn workflow_command(
        &self,
        command: WorkflowCommand<'_>,
    ) -> Result<WorkflowResponse, WorkflowCommandError> {
        self.with_file_history(false, |_, workspace, policy| {
            self.workflow()?.execute(command, workspace, policy)
        })?
    }
}

struct JournaledRun {
    run: OwnedWorkflowRun<String>,
    transitions: Vec<RunTransition<String>>,
}

impl JournaledRun {
    fn replay(
        workflow: Workflow,
        transitions: Vec<RunTransition<String>>,
    ) -> Result<Self, RunReplayError> {
        let run = OwnedWorkflowRun::replay(workflow, transitions.iter().cloned())?;
        Ok(Self { run, transitions })
    }

    fn apply(&mut self, transition: RunTransition<String>) -> Result<(), RunError> {
        let (step, action, result) = match &transition {
            RunTransition::Start { step } => (step, "start", self.run.start(step)),
            RunTransition::Finish { step, outcome } => {
                (step, "finish", self.run.finish(step, outcome.clone()))
            }
        };
        result.inspect_err(|error| agentor_diagnostics::warn!(event = "workflow_transition_rejected", step = step.as_str(), action, error = %error))?;
        agentor_diagnostics::info!(
            event = "workflow_transition_recorded",
            step = step.as_str(),
            action,
            position = self.transitions.len()
        );
        self.transitions.push(transition);
        Ok(())
    }
}

/// Owns one manual run and its accepted transitions until the run is closed.
#[derive(Default)]
pub struct ManualWorkflowRuns {
    active: Option<JournaledRun>,
}

impl ManualWorkflowRuns {
    /// Executes an operation for callers that own a standalone journal.
    pub fn execute(
        &mut self,
        command: WorkflowCommand<'_>,
        workspace: &Workspace,
        policy: PermissionPolicy,
    ) -> Result<WorkflowResponse, WorkflowCommandError> {
        use WorkflowCommand as Command;
        use WorkflowResponse as Response;
        let active = || self.active().ok_or(WorkflowRunError::NoRun);
        Ok(match command {
            Command::Open(path) => {
                self.open_path(&workspace.root().join(path))?;
                Response::Opened
            }
            Command::Load(path) => {
                self.load(&workspace.root().join(path))?;
                Response::Loaded
            }
            Command::Save(path) => {
                self.save(workspace, path, policy)?;
                Response::Saved
            }
            Command::Show => {
                let run = active()?;
                let spec = run.workflow().spec();
                let steps = spec
                    .steps
                    .iter()
                    .map(|step| {
                        let status = run
                            .status(&step.id)
                            .unwrap_or_else(|| unreachable!("step belongs to run"));
                        (step.id.clone(), status.clone())
                    })
                    .collect();
                Response::Overview {
                    name: spec.workflow.name.clone(),
                    steps,
                }
            }
            Command::Ready => Response::Ready(
                active()?
                    .ready_steps()
                    .map(|step| step.id.clone())
                    .collect(),
            ),
            Command::Step(id) => {
                let status = active()?.status(&id).ok_or_else(|| {
                    WorkflowRunError::Transition(RunError::UnknownStep(id.clone()))
                })?;
                Response::Step(id, status.clone())
            }
            Command::Apply(transition) => {
                use snapshot::SnapshotStepState::{Failed, Running, Succeeded};
                let (id, status) = match &transition {
                    RunTransition::Start { step } => (step.clone(), Running),
                    RunTransition::Finish { step, outcome } => (
                        step.clone(),
                        match outcome {
                            StepOutcome::Succeeded(_) => Succeeded,
                            StepOutcome::Failed { .. } => Failed,
                        },
                    ),
                };
                self.apply(transition)?;
                Response::Applied(id, status)
            }
            Command::Close(mode) => Response::Closed(self.close(mode)?),
        })
    }

    fn ensure_closed(&self) -> Result<(), WorkflowAlreadyOpen> {
        if self.active.is_some() {
            return Err(WorkflowAlreadyOpen);
        }
        Ok(())
    }

    /// Takes ownership of a validated graph. An existing run is kept intact.
    pub fn open(&mut self, workflow: Workflow) -> Result<(), WorkflowAlreadyOpen> {
        self.ensure_closed()?;
        self.active = Some(JournaledRun {
            run: OwnedWorkflowRun::from_workflow(workflow),
            transitions: Vec::new(),
        });
        Ok(())
    }

    /// Reads and validates a bounded TOML definition into an empty run slot.
    pub fn open_path(&mut self, path: &Path) -> Result<(), WorkflowOpenError> {
        self.ensure_closed()?;
        Ok(self.open(load_workflow(path)?)?)
    }

    /// Replays a journal in order. On error the current state is unchanged.
    pub fn restore(
        &mut self,
        workflow: Workflow,
        transitions: Vec<RunTransition<String>>,
    ) -> Result<(), WorkflowRestoreError> {
        self.ensure_closed()?;
        self.active = Some(JournaledRun::replay(workflow, transitions)?);
        Ok(())
    }

    pub fn active(&self) -> Option<&OwnedWorkflowRun<String>> {
        self.active.as_ref().map(|active| &active.run)
    }

    /// Loads a validated snapshot into an empty run slot without executing steps.
    pub fn load(&mut self, path: &Path) -> Result<(), WorkflowLoadError> {
        self.ensure_closed()?;
        self.active = Some(snapshot::load_and_replay(path)?);
        Ok(())
    }

    /// Borrows the validated graph and journal in recording order.
    pub fn snapshot(&self) -> Option<(&WorkflowSpec, &[RunTransition<String>])> {
        let active = self.active.as_ref()?;
        Some((active.run.workflow().spec(), &active.transitions))
    }

    /// Records a transition only if the run accepts it.
    pub fn apply(&mut self, transition: RunTransition<String>) -> Result<(), WorkflowRunError> {
        let active = self.active.as_mut().ok_or(WorkflowRunError::NoRun)?;
        Ok(active.apply(transition)?)
    }

    /// Drops the graph and journal. Unfinished runs require explicit discard.
    pub fn close(&mut self, mode: CloseMode) -> Result<CloseOutcome, WorkflowRunError> {
        let active = self.active().ok_or(WorkflowRunError::NoRun)?;
        let outcome = match (active.is_finished(), mode) {
            (true, _) => CloseOutcome::Finished,
            (false, CloseMode::DiscardUnfinished) => CloseOutcome::Discarded,
            (false, CloseMode::FinishedOnly) => return Err(WorkflowRunError::Unfinished),
        };
        self.active = None;
        Ok(outcome)
    }

    /// Publishes the active journal to a new workspace path if project writes are allowed.
    pub fn save(
        &self,
        workspace: &Workspace,
        path: &Path,
        policy: PermissionPolicy,
    ) -> Result<(), WorkflowRunError> {
        if policy.evaluate(PermissionAction::WriteProject) != PermissionDecision::Allow {
            return Err(WorkflowRunError::WriteDenied);
        }
        let (spec, transitions) = self.snapshot().ok_or(WorkflowRunError::NoRun)?;
        Ok(snapshot::save(workspace, path, spec, transitions)?)
    }
}
