use std::{error::Error, io::Write};

use agentor_runtime::{
    RuntimeError, SessionHandle,
    background::PromptError,
    tasks::{CancelOutcome, TaskOutcome, TaskType},
};
use agentor_tui::{TerminalEvent, TerminalRenderer, TerminalStatus};

#[cfg(test)]
#[path = "background_prompt_tests.rs"]
mod tests;

#[cfg(test)]
pub(super) async fn handle(
    command: &str,
    argument: &str,
    session: &SessionHandle,
    output: &mut impl Write,
) -> Result<bool, Box<dyn Error>> {
    handle_with_status(command, argument, session, output, None).await
}

pub(super) async fn handle_with_status(
    command: &str,
    argument: &str,
    session: &SessionHandle,
    output: &mut impl Write,
    status: Option<&TerminalStatus>,
) -> Result<bool, Box<dyn Error>> {
    let mut renderer = TerminalRenderer::new(output);
    match command {
        "/ask-start" => match session.start_background_prompt(argument) {
            Ok((key, _)) => renderer.render(TerminalEvent::Result(&format!(
                "Background prompt #{} · Started",
                key.local_number()
            )))?,
            Err(RuntimeError::BackgroundPrompt(PromptError::EmptyPrompt)) => {
                renderer.render(TerminalEvent::Error("Usage: /ask-start <prompt>"))?
            }
            Err(error) => renderer.render(TerminalEvent::Error(&error.to_string()))?,
        },
        "/ask-status" => {
            if !argument.trim().is_empty() {
                renderer.render(TerminalEvent::Error("Usage: /ask-status"))?;
                return Ok(true);
            }
            let tasks = session.tasks_by_type(TaskType::Prompt)?;
            if tasks.is_empty() {
                renderer.render(TerminalEvent::Result("No background prompts."))?;
            }
            for task in tasks {
                renderer.render(TerminalEvent::Result(&format!(
                    "Background prompt #{} · {:?}",
                    task.key.local_number(),
                    task.status
                )))?;
            }
        }
        "/ask-wait" | "/ask-cancel" => {
            const INVALID_ID: &str = "Specify an ID from /ask-status.";
            let Some(key) = super::find_task(session, TaskType::Prompt, argument.trim())? else {
                renderer.render(TerminalEvent::Error(INVALID_ID))?;
                return Ok(true);
            };
            if command == "/ask-cancel" {
                renderer.render(match session.cancel_task(key)? {
                    CancelOutcome::Requested => TerminalEvent::Result("Cancellation requested."),
                    CancelOutcome::AlreadyFinishedOrCancelling => {
                        TerminalEvent::Result("Task is already finished or cancelling.")
                    }
                    CancelOutcome::NotFound => TerminalEvent::Error(INVALID_ID),
                })?;
            } else if let Some(outcome) = super::wait_or_interrupt(session.wait_prompt(key)).await?
            {
                let Some(outcome) = outcome? else {
                    renderer.render(TerminalEvent::Error(INVALID_ID))?;
                    return Ok(true);
                };
                renderer.render(TerminalEvent::Result(&format!(
                    "Background prompt #{} · {:?}",
                    key.local_number(),
                    outcome.status()
                )))?;
                match outcome.as_ref() {
                    TaskOutcome::Completed(text) => {
                        if let Some(status) = status {
                            status.markdown_delta(text)?;
                            status.finish_markdown()?;
                        } else {
                            renderer.render(TerminalEvent::TextDelta(text))?;
                            renderer.finish()?;
                        }
                    }
                    TaskOutcome::Failed(error) => {
                        renderer.render(TerminalEvent::Error(&error.to_string()))?;
                    }
                    TaskOutcome::Cancelled | TaskOutcome::Interrupted => {}
                }
            } else {
                renderer.render(TerminalEvent::Result(
                    "Stopped waiting; prompt still in background.",
                ))?;
            }
        }
        _ => return Ok(false),
    }
    Ok(true)
}
