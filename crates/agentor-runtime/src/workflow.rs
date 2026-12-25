//! Manual workflow runs, saved on the session's tape, and versioned snapshot
//! files. No steps are executed here.

use std::path::Path;

use agentor_core::{PermissionAction, PermissionDecision, PermissionPolicy};
use agentor_tools::Workspace;
pub use agentor_workflows::{
    OwnedWorkflowRun, RunError, RunTransition, StepId, StepOutcome, StepStatus, Workflow,
    WorkflowSpec,
};
use thiserror::Error;

use crate::session_store::SessionTape;
pub use crate::workflow_check::WorkflowCheckError;
use crate::workflow_check::load_workflow;
use crate::{RuntimeError, SessionHandle};

mod journal;
pub mod snapshot;

use journal::JournaledRun;
pub use journal::WorkflowJournalError;

#[derive(Debug, Error)]
#[error("a manual workflow run is already open")]
pub struct WorkflowAlreadyOpen;

#[derive(Debug, Error)]
pub enum WorkflowOpenError {
    #[error(transparent)]
    AlreadyOpen(#[from] WorkflowAlreadyOpen),
    #[error(transparent)]
    Check(#[from] WorkflowCheckError),
    #[error(transparent)]
    Journal(#[from] WorkflowJournalError),
}

#[derive(Debug, Error)]
pub enum WorkflowLoadError {
    #[error(transparent)]
    AlreadyOpen(#[from] WorkflowAlreadyOpen),
    #[error(transparent)]
    Snapshot(#[from] snapshot::SnapshotError),
    #[error(transparent)]
    Journal(#[from] WorkflowJournalError),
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
    Journal(#[from] WorkflowJournalError),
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

    /// The name of the manual run this session has open, also during a turn.
    pub fn open_workflow(&self) -> Result<Option<String>, RuntimeError> {
        Ok(self
            .workflow()?
            .active()
            .map(|run| run.workflow().spec().workflow.name.clone()))
    }
}

/// Owns the manual run of one session. Every accepted change is on the
/// session's tape before it takes effect here, so a failed write changes
/// nothing and a reopened session continues the same run.
pub struct ManualWorkflowRuns {
    tape: SessionTape,
    active: Option<JournaledRun>,
}

impl ManualWorkflowRuns {
    /// The runs of the session `tape` belongs to, with the one it left open.
    pub fn of(tape: SessionTape) -> Result<Self, WorkflowJournalError> {
        let active = journal::restore(&tape)?;
        Ok(Self { tape, active })
    }

    /// Executes one operation.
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
    pub fn open(&mut self, workflow: Workflow) -> Result<(), WorkflowOpenError> {
        self.ensure_closed()?;
        Ok(self.start(JournaledRun::new(workflow))?)
    }

    fn start(&mut self, run: JournaledRun) -> Result<(), WorkflowJournalError> {
        journal::opened(&self.tape, &run)?;
        self.active = Some(run);
        Ok(())
    }

    /// Reads and validates a bounded TOML definition into an empty run slot.
    pub fn open_path(&mut self, path: &Path) -> Result<(), WorkflowOpenError> {
        self.ensure_closed()?;
        self.open(load_workflow(path)?)
    }

    pub fn active(&self) -> Option<&OwnedWorkflowRun<String>> {
        self.active.as_ref().map(|active| &active.run)
    }

    /// Loads a validated snapshot into an empty run slot without executing steps.
    pub fn load(&mut self, path: &Path) -> Result<(), WorkflowLoadError> {
        self.ensure_closed()?;
        Ok(self.start(snapshot::load_and_replay(path)?)?)
    }

    /// Borrows the validated graph and journal in recording order.
    pub fn snapshot(&self) -> Option<(&WorkflowSpec, &[RunTransition<String>])> {
        let active = self.active.as_ref()?;
        Some((active.run.workflow().spec(), &active.transitions))
    }

    /// Records a transition only if the run accepts it.
    pub fn apply(&mut self, transition: RunTransition<String>) -> Result<(), WorkflowRunError> {
        let mut next = self.active.clone().ok_or(WorkflowRunError::NoRun)?;
        next.apply(transition.clone())?;
        journal::advanced(&self.tape, &transition)?;
        self.active = Some(next);
        Ok(())
    }

    /// Closes the run; its records stay on the tape. Unfinished runs require explicit discard.
    pub fn close(&mut self, mode: CloseMode) -> Result<CloseOutcome, WorkflowRunError> {
        let active = self.active().ok_or(WorkflowRunError::NoRun)?;
        let outcome = match (active.is_finished(), mode) {
            (true, _) => CloseOutcome::Finished,
            (false, CloseMode::DiscardUnfinished) => CloseOutcome::Discarded,
            (false, CloseMode::FinishedOnly) => return Err(WorkflowRunError::Unfinished),
        };
        journal::closed(&self.tape)?;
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
