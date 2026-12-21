//! A scrollback preview only: never send restored messages back as fresh input.
use std::io::{self, Write};

use agentor_protocol::DialogueMessage;
use agentor_runtime::{RestoredEntry, SessionHandle, goal::GoalSnapshot};
use agentor_tui::{TerminalEvent, TerminalRenderer, TerminalStatus};

const RECENT_ENTRIES: usize = 40;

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
    let transcript = session.restored_transcript();
    let (omitted, entries) = match &transcript {
        Ok(transcript) => transcript.tail(RECENT_ENTRIES),
        Err(_) => {
            // A parked turn may still own the session. Its published dialogue is
            // available without disturbing that turn or blocking the switch.
            let omitted = snapshot.messages.len().saturating_sub(RECENT_ENTRIES);
            let entries = snapshot.messages[omitted..]
                .iter()
                .map(RestoredEntry::Message)
                .collect();
            (omitted, entries)
        }
    };
    render_history(&mut renderer, status, omitted, entries)?;
    if let Some(tool) = snapshot.active_tool {
        renderer.render(TerminalEvent::Result(&format!("Running: {}", tool.name)))?;
    }
    Ok(())
}

fn render_history<'a>(
    renderer: &mut TerminalRenderer<impl Write>,
    status: Option<&TerminalStatus>,
    omitted: usize,
    entries: impl IntoIterator<Item = RestoredEntry<'a>>,
) -> io::Result<()> {
    let mut entries = entries.into_iter().peekable();
    if entries.peek().is_none() {
        return Ok(());
    }
    renderer.render(TerminalEvent::Result(
        "Resumed conversation · recent history",
    ))?;
    if omitted != 0 {
        renderer.render(TerminalEvent::Result("Earlier history is hidden"))?;
    }
    for entry in entries {
        match entry {
            RestoredEntry::Message(message) => {
                let (label, text) = match message {
                    DialogueMessage::User(text) | DialogueMessage::UserMedia { text, .. } => {
                        ("You", text)
                    }
                    DialogueMessage::Agent(text) => ("Agentor", text),
                };
                if text.trim().is_empty() {
                    continue;
                }
                match (status, message) {
                    (
                        Some(screen),
                        DialogueMessage::User(_) | DialogueMessage::UserMedia { .. },
                    ) => {
                        screen.restore_prompt(&super::pending_input::display_text(text))?;
                    }
                    (Some(screen), DialogueMessage::Agent(_)) => screen.restore_response(text)?,
                    (None, _) => {
                        renderer.render(TerminalEvent::TextDelta(&format!("{label}: {text}\n")))?
                    }
                }
            }
            RestoredEntry::Tool(tool) => {
                let detail = match tool.outcome {
                    Some(true) => "Done",
                    Some(false) => "Failed",
                    None => "No recorded result",
                };
                if let Some(screen) = status {
                    screen.tool_result(
                        &tool.label,
                        if tool.outcome.is_none() { detail } else { "" },
                        tool.outcome,
                    )?;
                } else {
                    renderer
                        .render(TerminalEvent::Result(&format!("{} · {detail}", tool.label)))?;
                }
            }
        }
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

#[cfg(test)]
mod tests {
    use super::*;
    use agentor_runtime::RestoredTool;

    #[test]
    fn prints_committed_rows_in_order_with_neutral_missing_result() {
        let prompt = DialogueMessage::User("Look at this".into());
        let reply = DialogueMessage::Agent("Done inspecting".into());
        let tool = RestoredTool {
            after: 1,
            label: "read README.md".into(),
            outcome: None,
            details: None,
        };
        let mut bytes = Vec::new();
        render_history(
            &mut TerminalRenderer::new(&mut bytes),
            None,
            2,
            [
                RestoredEntry::Message(&prompt),
                RestoredEntry::Tool(&tool),
                RestoredEntry::Message(&reply),
            ],
        )
        .unwrap();
        let text = String::from_utf8(bytes).unwrap();
        let ordered = [
            "Earlier history is hidden",
            "You: Look at this",
            "read README.md · No recorded result",
            "Agentor: Done inspecting",
        ]
        .map(|line| {
            text.find(line)
                .unwrap_or_else(|| panic!("missing {line}: {text}"))
        });
        assert!(ordered.windows(2).all(|pair| pair[0] < pair[1]));
    }
}
