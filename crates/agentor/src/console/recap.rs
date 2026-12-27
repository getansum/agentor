//! A scrollback preview only: never send restored messages back as fresh input.
use std::io::{self, Write};

use agentor_protocol::{TextState, ToolStatus, Transcript, TranscriptItem};
use agentor_runtime::{SessionHandle, goal::GoalSnapshot};
use agentor_tui::{TerminalEvent, TerminalRenderer, TerminalStatus};

const RECENT_ENTRIES: usize = 40;

pub(super) fn show(
    session: &SessionHandle,
    output: &mut impl Write,
    status: Option<&TerminalStatus>,
) -> io::Result<()> {
    let mut renderer = TerminalRenderer::new(output);
    if let Some(line) = session.subscribe_goal().borrow().as_ref().map(goal_summary) {
        renderer.render(TerminalEvent::Result(&line))?;
    }
    let unsettled = session
        .recovery()
        .map_err(io::Error::other)?
        .unsettled
        .len();
    if unsettled != 0 {
        renderer.render(TerminalEvent::Result(&format!(
            "Saved actions: {unsettled} without a recorded outcome (not replayed). \
             They may still be running. See /tasks before retrying."
        )))?;
    }
    if let Some(name) = session.open_workflow().map_err(io::Error::other)? {
        renderer.render(TerminalEvent::Result(&format!(
            "Manual workflow run {name:?} is open. See /workflow-run show."
        )))?;
    }
    let transcript = session.transcript().map_err(io::Error::other)?;
    render_history(&mut renderer, status, &transcript)
}

/// The dialogue and the tools it used. A plain terminal gets the position of
/// every message `/fork` can end a copy at; the editor suggests them.
fn render_history(
    renderer: &mut TerminalRenderer<impl Write>,
    status: Option<&TerminalStatus>,
    transcript: &Transcript,
) -> io::Result<()> {
    let entries: Vec<_> = transcript
        .entries()
        .iter()
        .filter(|entry| match &entry.item {
            TranscriptItem::User { text, .. } | TranscriptItem::Agent { text, .. } => {
                !text.trim().is_empty()
            }
            TranscriptItem::Tool(_) | TranscriptItem::Compacted => true,
            TranscriptItem::Reasoning { .. } => false,
        })
        .collect();
    if entries.is_empty() {
        return Ok(());
    }
    renderer.render(TerminalEvent::Result(
        "Resumed conversation · recent history",
    ))?;
    let omitted = entries.len().saturating_sub(RECENT_ENTRIES);
    if omitted != 0 {
        renderer.render(TerminalEvent::Result("Earlier history is hidden"))?;
    }
    for entry in &entries[omitted..] {
        let at = entry.last.0;
        match (&entry.item, status) {
            (TranscriptItem::User { text, .. }, Some(screen)) => {
                screen.restore_prompt(&super::pending_input::display_text(text))?;
            }
            (TranscriptItem::User { text, .. }, None) => {
                renderer.render(TerminalEvent::TextDelta(&format!("[{at}] You: {text}\n")))?;
            }
            (
                TranscriptItem::Agent {
                    text,
                    state,
                    edited_by_user,
                },
                status,
            ) => {
                let edited;
                let text = if *edited_by_user {
                    edited = format!("[Edited by you]\n{text}");
                    &edited
                } else {
                    text
                };
                match status {
                    Some(screen) => screen.restore_response(text)?,
                    None if *state == TextState::Complete => renderer.render(
                        TerminalEvent::TextDelta(&format!("[{at}] Agentor: {text}\n")),
                    )?,
                    None => {
                        renderer.render(TerminalEvent::TextDelta(&format!("Agentor: {text}\n")))?
                    }
                }
                if *state == TextState::Partial {
                    renderer.render(TerminalEvent::Result("• Reply interrupted"))?;
                }
            }
            (TranscriptItem::Tool(tool), status) => {
                let (detail, ok) = match tool.status {
                    ToolStatus::Done => ("Done", Some(true)),
                    ToolStatus::Failed => ("Failed", Some(false)),
                    ToolStatus::Running => ("Running", None),
                    ToolStatus::Stopped => ("Stopped", None),
                    ToolStatus::Unknown => ("No recorded result", None),
                };
                let label = super::tool_progress::label(tool);
                match status {
                    Some(screen) => {
                        screen.tool_result(&label, if ok.is_none() { detail } else { "" }, ok)?;
                    }
                    None => {
                        renderer.render(TerminalEvent::Result(&format!("{label} · {detail}")))?;
                    }
                }
            }
            (TranscriptItem::Compacted, _) => {
                renderer.render(TerminalEvent::Divider("Earlier history was summarized"))?;
            }
            (TranscriptItem::Reasoning { .. }, _) => {}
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
    use agentor_protocol::{
        DialoguePayload, ModelPayload, Payload, Record, RecordKind, RecordSeq, SessionRefWire,
        StepCompleted, ToolCallRecord, ToolsPayload, UserMessage,
    };

    #[test]
    fn prints_recorded_rows_in_order_with_neutral_missing_result() {
        let user = |text: &str| {
            let message = UserMessage {
                text: text.into(),
                images: Vec::new(),
            };
            (
                RecordKind::UserMessage,
                Payload::Dialogue(DialoguePayload::UserMessage(message)),
            )
        };
        let mut payloads: Vec<_> = (0..RECENT_ENTRIES).map(|_| user("Earlier")).collect();
        payloads.push(user("Look at this"));
        payloads.push((
            RecordKind::ToolCall,
            Payload::Tools(ToolsPayload::Call(ToolCallRecord {
                call_id: "read".into(),
                name: "read".into(),
                arguments: serde_json::json!({"path": "README.md"}),
            })),
        ));
        payloads.push((
            RecordKind::AssistantMessage,
            Payload::Model(ModelPayload::StepCompleted(StepCompleted {
                text: Some("Done inspecting".into()),
                finish_reason: agentor_protocol::FinishReason::Stop,
                usage: None,
                model: None,
            })),
        ));
        let records: Vec<_> = (1..)
            .zip(payloads)
            .map(|(seq, (kind, payload))| Record {
                session: SessionRefWire {
                    conversation: "saved".into(),
                    seq: RecordSeq(seq),
                },
                at_ms: 0,
                kind,
                attempt: None,
                parent_attempt: None,
                payload,
            })
            .collect();
        let mut bytes = Vec::new();
        render_history(
            &mut TerminalRenderer::new(&mut bytes),
            None,
            &Transcript::saved(&records),
        )
        .unwrap();
        let text = String::from_utf8(bytes).unwrap();
        let ordered = [
            "Earlier history is hidden",
            "[41] You: Look at this",
            "Read README.md · No recorded result",
            "[43] Agentor: Done inspecting",
        ]
        .map(|line| {
            text.find(line)
                .unwrap_or_else(|| panic!("missing {line}: {text}"))
        });
        assert!(ordered.windows(2).all(|pair| pair[0] < pair[1]));
    }
}
