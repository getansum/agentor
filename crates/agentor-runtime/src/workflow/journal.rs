//! A manual run as records of the session's tape: opened with its graph,
//! advanced by every accepted transition, closed.

use agentor_protocol::{
    Payload, RecordKind, WorkflowAdvanced, WorkflowClosed, WorkflowOpened, WorkflowPayload,
};
use agentor_session_store::{SessionTape, TapeEntry, TapeError};
use agentor_storage::Seq;
use agentor_workflows::{
    OwnedWorkflowRun, RunError, RunReplayError, RunTransition, Workflow, WorkflowSpec,
};
use thiserror::Error;

/// The run could not be written to the session's tape or read back from it.
#[derive(Debug, Error)]
pub enum WorkflowJournalError {
    #[error("the workflow run could not be saved or read: {0}")]
    Tape(#[from] TapeError),
    /// The contents are withheld: they quote prompts and step results.
    #[error("the workflow record #{seq} of the session cannot be replayed")]
    Invalid { seq: u64 },
}

/// A run with the transitions that led to its state, in recording order.
#[derive(Clone)]
pub(super) struct JournaledRun {
    pub(super) run: OwnedWorkflowRun<String>,
    pub(super) transitions: Vec<RunTransition<String>>,
}

impl JournaledRun {
    pub(super) fn new(workflow: Workflow) -> Self {
        Self {
            run: OwnedWorkflowRun::from_workflow(workflow),
            transitions: Vec::new(),
        }
    }

    pub(super) fn replay(
        workflow: Workflow,
        transitions: Vec<RunTransition<String>>,
    ) -> Result<Self, RunReplayError> {
        let run = OwnedWorkflowRun::replay(workflow, transitions.iter().cloned())?;
        Ok(Self { run, transitions })
    }

    pub(super) fn apply(&mut self, transition: RunTransition<String>) -> Result<(), RunError> {
        let (step, action, result) = match &transition {
            RunTransition::Start { step } => (step, "start", self.run.start(step)),
            RunTransition::Finish { step, outcome } => {
                (step, "finish", self.run.finish(step, outcome.clone()))
            }
        };
        result.inspect_err(|error| agentor_diagnostics::warn!(event = "workflow_transition_rejected", step = step.as_str(), action, error = %error))?;
        agentor_diagnostics::info!(
            event = "workflow_transition_accepted",
            step = step.as_str(),
            action,
            position = self.transitions.len()
        );
        self.transitions.push(transition);
        Ok(())
    }
}

/// Records an opened run with the transitions it already has, all or nothing.
pub(super) fn opened(tape: &SessionTape, run: &JournaledRun) -> Result<(), WorkflowJournalError> {
    let definition = encode(run.run.workflow().spec())?;
    let mut entries = vec![entry(
        RecordKind::WorkflowOpened,
        WorkflowPayload::Opened(WorkflowOpened { definition }),
    )?];
    for transition in &run.transitions {
        entries.push(advanced_entry(transition)?);
    }
    tape.commit(&entries)?;
    Ok(())
}

pub(super) fn advanced(
    tape: &SessionTape,
    transition: &RunTransition<String>,
) -> Result<(), WorkflowJournalError> {
    tape.commit(&[advanced_entry(transition)?])?;
    Ok(())
}

pub(super) fn closed(tape: &SessionTape) -> Result<(), WorkflowJournalError> {
    tape.commit(&[entry(
        RecordKind::WorkflowClosed,
        WorkflowPayload::Closed(WorkflowClosed {}),
    )?])?;
    Ok(())
}

/// The run the tape leaves open, replayed without executing its steps.
pub(super) fn restore(tape: &SessionTape) -> Result<Option<JournaledRun>, WorkflowJournalError> {
    let mut open: Option<JournaledRun> = None;
    for record in tape.records_of(
        Seq(0),
        &[
            RecordKind::WorkflowOpened,
            RecordKind::WorkflowAdvanced,
            RecordKind::WorkflowClosed,
        ],
    )? {
        let seq = record.session.seq.0;
        let invalid = || WorkflowJournalError::Invalid { seq };
        let Payload::Workflow(payload) = record.payload else {
            return Err(invalid());
        };
        match payload {
            WorkflowPayload::Opened(WorkflowOpened { definition }) => {
                let spec: WorkflowSpec =
                    serde_json::from_value(definition).map_err(|_| invalid())?;
                let workflow = Workflow::new(spec).map_err(|_| invalid())?;
                open = Some(JournaledRun::new(workflow));
            }
            WorkflowPayload::Advanced(WorkflowAdvanced { transition }) => {
                let transition = serde_json::from_value(transition).map_err(|_| invalid())?;
                open.as_mut()
                    .ok_or_else(invalid)?
                    .apply(transition)
                    .map_err(|_| invalid())?;
            }
            WorkflowPayload::Closed(WorkflowClosed {}) => open = None,
            _ => return Err(invalid()),
        }
    }
    Ok(open)
}

fn advanced_entry(transition: &RunTransition<String>) -> Result<TapeEntry, WorkflowJournalError> {
    let transition = encode(transition)?;
    entry(
        RecordKind::WorkflowAdvanced,
        WorkflowPayload::Advanced(WorkflowAdvanced { transition }),
    )
}

fn encode(value: &impl serde::Serialize) -> Result<serde_json::Value, WorkflowJournalError> {
    Ok(serde_json::to_value(value).map_err(TapeError::from)?)
}

fn entry(kind: RecordKind, payload: WorkflowPayload) -> Result<TapeEntry, WorkflowJournalError> {
    Ok(TapeEntry::record(
        kind,
        None,
        None,
        &Payload::Workflow(payload),
    )?)
}

#[cfg(test)]
mod tests;
