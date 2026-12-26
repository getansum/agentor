use std::{error::Error, io::Write, num::NonZeroUsize};

use agentor_runtime::{CompactionClearOutcome, RuntimeError, SessionHandle};
use agentor_tui::{TerminalEvent, TerminalRenderer};

#[cfg(test)]
#[path = "compaction_tests.rs"]
mod tests;

pub(super) async fn generate(
    argument: &str,
    session: &SessionHandle,
    output: &mut impl Write,
) -> Result<(), Box<dyn Error>> {
    let mut renderer = TerminalRenderer::new(output);
    let Ok(count) = argument.trim().parse::<NonZeroUsize>() else {
        renderer.render(TerminalEvent::Error(
            "Usage: /compact-generate <positive turn count>",
        ))?;
        return Ok(());
    };
    renderer.render(TerminalEvent::Divider(
        "Compacting history… Ctrl+C to cancel.",
    ))?;
    match super::wait_or_interrupt(session.generate_compaction(count))
        .await?
        .transpose()
    {
        Ok(Some(())) => show_installed(&mut renderer, count)?,
        Ok(None) => renderer.render(TerminalEvent::Divider("Compaction cancelled."))?,
        Err(error @ RuntimeError::GenerateCompaction(_)) => {
            renderer.render(TerminalEvent::Error(&error.to_string()))?
        }
        Err(error) => return Err(error.into()),
    }
    Ok(())
}

pub(super) fn clear(
    argument: &str,
    session: &SessionHandle,
    output: &mut impl Write,
) -> Result<(), Box<dyn Error>> {
    let mut renderer = TerminalRenderer::new(output);
    if !argument.trim().is_empty() {
        renderer.render(TerminalEvent::Error("Usage: /compact-clear"))?;
        return Ok(());
    }
    let message = match session.clear_compaction()? {
        CompactionClearOutcome::Cleared => "Summary cleared",
        CompactionClearOutcome::NoSummary => "No compaction summary is installed.",
    };
    Ok(renderer.render(TerminalEvent::Result(message))?)
}

fn show_installed(
    renderer: &mut TerminalRenderer<impl Write>,
    count: NonZeroUsize,
) -> std::io::Result<()> {
    renderer.render(TerminalEvent::Divider(&format!(
        "Summary applied · {count} turns"
    )))
}
