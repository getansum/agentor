use std::{error::Error, io::Write, num::NonZeroUsize};

use agentor_runtime::{CompactionClearOutcome, RuntimeError, SessionHandle};
use agentor_tui::{TerminalEvent, TerminalRenderer};

#[cfg(test)]
#[path = "compaction_tests.rs"]
mod tests;

const MAX_ARGUMENT_BYTES: usize = 16 * 1024;
const USAGE: &str = "Usage: /compact <positive turn count> <summary>";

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

pub(super) fn run(
    argument: &str,
    session: &SessionHandle,
    output: &mut impl Write,
) -> Result<(), Box<dyn Error>> {
    let mut renderer = TerminalRenderer::new(output);
    let (turns, summary) = match parse(argument) {
        Ok(parsed) => parsed,
        Err(status) => {
            renderer.render(TerminalEvent::Error(status))?;
            return Ok(());
        }
    };
    match session.install_summary(turns, summary.to_owned()) {
        Ok(()) => show_installed(&mut renderer, turns)?,
        Err(error @ RuntimeError::Session(_)) => {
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

fn parse(argument: &str) -> Result<(NonZeroUsize, &str), &'static str> {
    if argument.len() > MAX_ARGUMENT_BYTES {
        return Err("Compaction arguments must not exceed 16 KiB.");
    }
    if argument
        .chars()
        .any(|ch| (ch.is_control() && ch != '\t') || matches!(ch, '\u{2028}' | '\u{2029}'))
    {
        return Err("Compaction requires a single line of text without control characters.");
    }
    let (count, summary) = argument
        .trim_start()
        .split_once(char::is_whitespace)
        .ok_or(USAGE)?;
    let summary = summary.trim_start();
    if summary.is_empty() || !count.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(USAGE);
    }
    let count = count.parse().map_err(|_| USAGE)?;
    Ok((count, summary))
}
