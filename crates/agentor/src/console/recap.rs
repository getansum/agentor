//! A scrollback preview only: never send restored messages back as fresh input.
use std::io::{self, Write};

use agentor_protocol::{DialogueMessage, SessionPhase};
use agentor_runtime::SessionHandle;
use agentor_tui::{TerminalEvent, TerminalRenderer, TerminalStatus};

pub(super) fn show(
    session: &SessionHandle,
    output: &mut impl Write,
    status: Option<&TerminalStatus>,
) -> io::Result<()> {
    let snapshot = session.snapshot();
    let mut renderer = TerminalRenderer::new(output);
    let messages = &snapshot.messages;
    if messages.is_empty() {
        return Ok(());
    }
    let from = messages
        .iter()
        .rposition(|m| matches!(m, DialogueMessage::User(_)))
        .unwrap_or(0);
    renderer.render(TerminalEvent::Result(
        "Resumed conversation · recent history",
    ))?;
    for (i, message) in messages.iter().enumerate() {
        if i != from && i < messages.len().saturating_sub(4) {
            continue;
        }
        let text = match message {
            DialogueMessage::User(text) | DialogueMessage::Agent(text) => text,
        };
        if text.trim().is_empty() {
            continue;
        }
        match (status, message) {
            (Some(screen), DialogueMessage::User(_)) => screen.restore_prompt(text)?,
            (Some(screen), DialogueMessage::Agent(_)) => screen.restore_response(text)?,
            (None, _) => {
                let label = match message {
                    DialogueMessage::User(_) => "You",
                    DialogueMessage::Agent(_) => "Agentor",
                };
                renderer.render(TerminalEvent::TextDelta(&format!("{label}: {text}\n")))?;
            }
        }
    }
    if let Some(tool) = snapshot.active_tool {
        renderer.render(TerminalEvent::Result(&format!("Running: {}", tool.name)))?;
    } else if matches!(snapshot.phase, SessionPhase::Idle | SessionPhase::Failed)
        && let Some((name, path, status)) = session.trailing_tool()
    {
        let detail = format!("{name} {} · {status}", path.as_deref().unwrap_or_default());
        renderer.render(TerminalEvent::Result(&format!(
            "Last tool: {} · no final reply",
            excerpt(&detail)
        )))?;
    }
    Ok(())
}

fn excerpt(text: &str) -> String {
    let compact = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if compact.chars().count() <= 360 {
        return compact;
    }
    let start = compact.chars().take(180).collect::<String>();
    let end = compact
        .char_indices()
        .rev()
        .nth(174)
        .map_or(0, |(index, _)| index);
    format!("{start} … {}", &compact[end..])
}
