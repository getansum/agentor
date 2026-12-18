//! A scrollback preview only: never send restored messages back as fresh input.
use std::io::{self, Write};

use agentor_protocol::{DialogueMessage, SessionPhase};
use agentor_runtime::{SessionHandle, goal::GoalSnapshot};
use agentor_tui::{TerminalEvent, TerminalRenderer, TerminalStatus};

pub(super) fn show(
    session: &SessionHandle,
    output: &mut impl Write,
    status: Option<&TerminalStatus>,
) -> io::Result<()> {
    let snapshot = session.snapshot();
    let mut renderer = TerminalRenderer::new(output);
    if let Some(line) = session.subscribe_goal().borrow().as_ref().map(goal_summary) {
        renderer.render(TerminalEvent::Result(&line))?;
    }
    let unknown = session.unresolved_attempts_at_open().len();
    if unknown != 0 {
        renderer.render(TerminalEvent::Result(&format!(
            "Saved actions: {unknown} with outcome_unknown at open (not replayed). \
             They may still be running. See /tasks before retrying."
        )))?;
    }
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
            (Some(screen), DialogueMessage::User(_)) => {
                screen.restore_prompt(&super::pending_input::display_text(text))?
            }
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

fn goal_summary(goal: &GoalSnapshot) -> String {
    let check = match goal.verification.as_ref() {
        Some(check) if check.passed => "passed",
        Some(_) => "failed",
        None => "not recorded",
    };
    format!(
        "Saved goal #{} (revision {}, {:?}): {} · verification: {check}",
        goal.id.0,
        goal.revision.0,
        goal.status,
        excerpt(&goal.spec.outcome)
    )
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
