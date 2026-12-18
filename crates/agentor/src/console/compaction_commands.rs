use std::{
    error::Error,
    io::{self, Write},
    num::NonZeroUsize,
};

use agentor_runtime::{
    RuntimeError, SessionHandle,
    task_control::CompactionStatus,
    tasks::{CancelOutcome, TaskType},
};
use agentor_tui::{TerminalEvent, TerminalRenderer};

#[cfg(test)]
#[path = "compaction_commands_tests.rs"]
mod tests;

pub(super) async fn handle(
    command: &str,
    argument: &str,
    session: &SessionHandle,
    output: &mut impl Write,
) -> Result<bool, Box<dyn Error>> {
    let mut renderer = TerminalRenderer::new(output);
    match command {
        "/compact-start" => match argument.trim().parse::<NonZeroUsize>() {
            Ok(count) => match session.start_compaction(count) {
                Ok((key, _)) => renderer.render(TerminalEvent::Divider(&format!(
                    "Compaction #{} · Started",
                    key.local_number()
                )))?,
                Err(error) => renderer.render(TerminalEvent::Error(&error.to_string()))?,
            },
            Err(_) => renderer.render(TerminalEvent::Error(
                "Usage: /compact-start <positive turn count>",
            ))?,
        },
        "/compact-status" if argument.trim().is_empty() => {
            if let Some(status) = session.compaction_status()? {
                render_status(&mut renderer, &status)?;
            } else {
                renderer.render(TerminalEvent::Result("No background compaction."))?;
            }
        }
        "/compact-status" => renderer.render(TerminalEvent::Error("Usage: /compact-status"))?,
        "/compact-wait" | "/compact-cancel" | "/compact-install" => {
            let id = argument.trim();
            let Ok(id) = id.strip_prefix('#').unwrap_or(id).parse::<usize>() else {
                renderer.render(TerminalEvent::Error(
                    "Specify a compaction ID from /compact-status.",
                ))?;
                return Ok(true);
            };
            const NOT_CURRENT: &str = "No current compaction with that ID.";
            if command == "/compact-install" {
                match session.install_compaction_number(id) {
                    Ok(()) => renderer.render(TerminalEvent::Divider("Summary applied"))?,
                    Err(error @ RuntimeError::InstallCompaction(_)) => {
                        renderer.render(TerminalEvent::Error(&error.to_string()))?
                    }
                    Err(error) => return Err(error.into()),
                }
            } else if command == "/compact-wait" {
                match super::wait_or_interrupt(session.wait_compaction(id))
                    .await?
                    .transpose()?
                {
                    Some(Some(status)) => render_status(&mut renderer, &status)?,
                    Some(None) => renderer.render(TerminalEvent::Error(NOT_CURRENT))?,
                    None => renderer.render(TerminalEvent::Result(
                        "Stopped waiting; compaction still in background.",
                    ))?,
                }
            } else if let Some(key) = session.task_key(TaskType::Compaction, id)? {
                renderer.render(match session.cancel_task(key)? {
                    CancelOutcome::Requested => {
                        TerminalEvent::Result("Compaction cancellation requested.")
                    }
                    CancelOutcome::AlreadyFinishedOrCancelling => {
                        TerminalEvent::Result("Compaction is already finished or cancelling.")
                    }
                    CancelOutcome::NotFound => TerminalEvent::Error(NOT_CURRENT),
                })?;
            } else {
                renderer.render(TerminalEvent::Error(NOT_CURRENT))?;
            }
        }
        _ => return Ok(false),
    }
    Ok(true)
}

fn render_status(
    renderer: &mut TerminalRenderer<impl Write>,
    status: &CompactionStatus,
) -> io::Result<()> {
    let state = if status.status == agentor_runtime::tasks::TaskStatus::Completed {
        "Summary ready".to_owned()
    } else {
        format!("{:?}", status.status)
    };
    renderer.render(TerminalEvent::Divider(&format!(
        "Compaction #{} · {state}",
        status.number
    )))?;
    if let Some(error) = status.error() {
        renderer.render(TerminalEvent::Error(&error.to_string()))?;
    }
    Ok(())
}
