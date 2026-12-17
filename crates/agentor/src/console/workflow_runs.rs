use std::{
    io::{self, Write},
    path::Path,
};

use agentor_runtime::{
    SessionHandle,
    workflow::{
        CloseMode, CloseOutcome, RunTransition, StepId, StepOutcome, StepStatus, WorkflowCommand,
        WorkflowCommandError, WorkflowLoadError, WorkflowResponse, WorkflowRunError,
        snapshot::SnapshotError,
    },
};
use agentor_tui::{TerminalEvent, TerminalRenderer};

pub(super) mod snapshot;

const USAGE: &str = "Usage: /workflow-run [open <path> | show | step <id> | ready | start <id> | \
                     success <id> <result> | failure <id> <reason> | close [--discard] | \
                     save <path> | load <path>]";

pub(super) fn handle(
    session: &SessionHandle,
    argument: &str,
    output: &mut impl Write,
) -> io::Result<()> {
    dispatch(argument, output, |command| {
        session.workflow_command(command)
    })
}

fn parse(argument: &str) -> Result<WorkflowCommand<'_>, String> {
    use WorkflowCommand as Command;
    let (action, details) = split_word(argument.trim_start());
    if !details.trim().is_empty() {
        let path = Path::new(details);
        match action {
            "open" => return Ok(Command::Open(path)),
            "load" => return Ok(Command::Load(path)),
            "save" => return Ok(Command::Save(path)),
            _ => {}
        }
    }
    let details = details.trim_end();
    let (id, note) = split_word(details);
    let step = || StepId::new(id).map_err(|error| error.to_string());
    Ok(match action {
        "" | "show" if details.is_empty() => Command::Show,
        "ready" if details.is_empty() => Command::Ready,
        "close" if details.is_empty() => Command::Close(CloseMode::FinishedOnly),
        "close" if details == "--discard" => Command::Close(CloseMode::DiscardUnfinished),
        "step" if !id.is_empty() && note.is_empty() => Command::Step(step()?),
        "start" if !id.is_empty() && note.is_empty() => {
            Command::Apply(RunTransition::Start { step: step()? })
        }
        "success" | "failure" if !id.is_empty() && !note.is_empty() => {
            Command::Apply(RunTransition::Finish {
                step: step()?,
                outcome: if action == "success" {
                    StepOutcome::Succeeded(note.to_owned())
                } else {
                    StepOutcome::Failed {
                        reason: note.to_owned(),
                        partial: None,
                    }
                },
            })
        }
        _ => return Err(USAGE.to_owned()),
    })
}

fn split_word(input: &str) -> (&str, &str) {
    let (word, rest) = input.split_once(char::is_whitespace).unwrap_or((input, ""));
    (word, rest.trim_start())
}

fn diagnostic(error: WorkflowCommandError) -> String {
    match error {
        WorkflowCommandError::Run(WorkflowRunError::NoRun) => {
            "No manual workflow run. Use /workflow-run open <path>.".to_owned()
        }
        WorkflowCommandError::Run(WorkflowRunError::Unfinished) => {
            "Manual workflow run is unfinished. Use /workflow-run close --discard to discard it."
                .to_owned()
        }
        WorkflowCommandError::Run(WorkflowRunError::WriteDenied) => {
            "Saving a workflow run requires project write permission.".to_owned()
        }
        WorkflowCommandError::Load(WorkflowLoadError::Snapshot(
            SnapshotError::InvalidTransition { index },
        )) => format!("Invalid workflow transition at index {index}."),
        error => error.to_string(),
    }
}

/// Complete the operation before any I/O. Failed acknowledgements never undo transitions.
fn dispatch<'a>(
    argument: &'a str,
    output: &mut impl Write,
    execute: impl FnOnce(WorkflowCommand<'a>) -> Result<WorkflowResponse, WorkflowCommandError>,
) -> io::Result<()> {
    use WorkflowResponse as Response;
    let result = parse(argument).and_then(|command| execute(command).map_err(diagnostic));
    let mut renderer = TerminalRenderer::new(output);
    let message = match result {
        Err(error) => return renderer.render(TerminalEvent::Error(&error)),
        Ok(Response::Opened) => "Manual workflow run opened.",
        Ok(Response::Loaded) => "Manual workflow run loaded.",
        Ok(Response::Saved) => "Manual workflow run saved.",
        Ok(Response::Closed(CloseOutcome::Finished)) => "Manual workflow run closed.",
        Ok(Response::Closed(CloseOutcome::Discarded)) => "Manual workflow run discarded.",
        Ok(Response::Applied(id, status)) => {
            return renderer.render(TerminalEvent::Result(&format!("{id}: {status:?}")));
        }
        Ok(Response::Step(id, status)) => return show_step(&id, &status, &mut renderer),
        Ok(Response::Overview { name, steps }) => {
            renderer.render(TerminalEvent::Result(&format!("Workflow · {name:?}")))?;
            for (id, status) in steps {
                show_step(&id, &status, &mut renderer)?;
            }
            return Ok(());
        }
        Ok(Response::Ready(ids)) if ids.is_empty() => "No ready steps.",
        Ok(Response::Ready(ids)) => {
            for id in ids {
                renderer.render(TerminalEvent::Result(id.as_str()))?;
            }
            return Ok(());
        }
    };
    renderer.render(TerminalEvent::Result(message))
}

fn show_step(
    id: &StepId,
    status: &StepStatus<String>,
    renderer: &mut TerminalRenderer<impl Write>,
) -> io::Result<()> {
    let status = match status {
        StepStatus::Pending => "Pending".to_owned(),
        StepStatus::Ready => "Ready".to_owned(),
        StepStatus::Running => "Running".to_owned(),
        StepStatus::Finished(StepOutcome::Succeeded(result)) => format!("Succeeded: {result}"),
        StepStatus::Finished(StepOutcome::Failed { reason, .. }) => format!("Failed: {reason}"),
        StepStatus::Blocked { failed_step } => format!("Blocked by {failed_step}"),
    };
    renderer.render(TerminalEvent::Result(&format!("{id}: {status}")))
}

#[cfg(test)]
mod tests;
