//! Presentation and commands for the active conversation's editable input.
use agentor_runtime::{InputKind, PendingInput, PendingMessage};
use agentor_tui::{PromptInput, PromptLine, TerminalEvent, TerminalRenderer};
use std::io::{self, Write};

pub(super) fn display_text(text: &str) -> std::borrow::Cow<'_, str> {
    use agentor_protocol::QuestionAnswer;
    let Some(reply) = PendingMessage::deferred_answer(text) else {
        return text.into();
    };
    let value = match reply.answer {
        QuestionAnswer::Selected(ids) => ids.join(", "),
        QuestionAnswer::Text(value) => value,
        QuestionAnswer::Skipped => "Skipped".into(),
    };
    format!("Answer #{} · {value}", reply.question_id.0).into()
}

pub(super) fn show_delivery(status: &agentor_tui::TerminalStatus, text: &str) -> io::Result<()> {
    if let Some(reply) = PendingMessage::deferred_answer(text) {
        status.tool_result(
            &format!("Answer #{} delivered", reply.question_id.0),
            "",
            Some(true),
        )
    } else {
        status.restore_prompt(text)
    }
}

pub(super) fn enqueue(
    queue: &PendingInput,
    kind: InputKind,
    text: String,
    input: &mut impl PromptInput,
    renderer: &mut TerminalRenderer<impl Write>,
) -> io::Result<()> {
    if let Err(error) = queue.push(kind, text.clone()) {
        input.restore_draft(text);
        renderer.render(TerminalEvent::Error(&error.to_string()))?;
    }
    Ok(())
}

pub(super) fn display(
    queue: &PendingInput,
    status: &agentor_tui::TerminalStatus,
) -> io::Result<()> {
    let (paused, messages) = queue.snapshot();
    let mut rows = Vec::new();
    if let Some(q) = queue.question() {
        rows.push(format!("  ? /question · {}", q.text));
    }
    if paused {
        rows.push("  Paused · /queue resume".into());
    }
    for item in messages.iter().take(3) {
        let label = if item.kind == InputKind::Steer {
            "↳ Pending"
        } else {
            "○ Next"
        };
        let text: String = display_text(&item.text).chars().take(160).collect();
        rows.push(format!(
            "  {label} #{}  {}",
            item.id,
            text.split_whitespace().collect::<Vec<_>>().join(" ")
        ));
    }
    if messages.len() > 3 {
        rows.push(format!("  +{} more · /queue", messages.len() - 3));
    }
    let unknown = queue.unconfirmed().len();
    if unknown > 0 {
        rows.push(format!("  {unknown} delivery outcome(s) unknown · /queue"));
    }
    status.pending_input(rows, unknown > 0 || !messages.is_empty())
}

pub(super) fn manage(
    argument: &str,
    queue: &PendingInput,
    input: &mut impl PromptInput,
    renderer: &mut TerminalRenderer<impl Write>,
) -> io::Result<()> {
    let (action, value) = argument
        .trim()
        .split_once(char::is_whitespace)
        .unwrap_or((argument.trim(), ""));
    let value = value.trim();
    match action {
        "" if input.status().is_some() => {
            let (paused, messages) = queue.snapshot();
            let mut options: Vec<_> = messages
                .iter()
                .map(|m| format!("{:?} · {}", m.kind, display_text(&m.text)))
                .collect();
            options.extend([
                "Add next task".into(),
                if paused { "Resume" } else { "Pause" }.into(),
                "Clear queue".into(),
            ]);
            let Some(index) = super::choose(input, renderer.output_mut(), "Queue > ", options)?
            else {
                return Ok(());
            };
            if let Some(item) = messages.get(index) {
                let action = match super::choose(
                    input,
                    renderer.output_mut(),
                    "Message > ",
                    vec!["Edit".into(), "Remove".into()],
                )? {
                    Some(0) => "edit",
                    Some(1) => "remove",
                    _ => return Ok(()),
                };
                return manage(&format!("{action} {}", item.id), queue, input, renderer);
            }
            match index - messages.len() {
                0 => input.restore_draft("/next ".into()),
                1 => queue.pause(!paused),
                _ => return manage("clear", queue, input, renderer),
            }
        }
        "" | "list" => {
            let (paused, messages) = queue.snapshot();
            renderer.render(TerminalEvent::Result(&format!(
                "Queue: {}{}",
                messages.len(),
                if paused { " · paused" } else { "" }
            )))?;
            for item in messages {
                renderer.render(TerminalEvent::Result(&format!(
                    "#{} {:?} · {}",
                    item.id,
                    item.kind,
                    display_text(&item.text)
                )))?;
            }
            for item in queue.unconfirmed() {
                renderer.render(TerminalEvent::Result(&format!(
                    "#{} {:?} · delivery unconfirmed: {}\nInspect history; not resent automatically. /queue forget {} dismisses this notice.",
                    item.id, item.kind, display_text(&item.text), item.id
                )))?;
            }
        }
        "forget" if !value.is_empty() => {
            if let Ok(id) = value.trim_start_matches('#').parse()
                && queue.forget_unconfirmed(id)?
            {
                return Ok(());
            }
            renderer.render(TerminalEvent::Error("No unconfirmed handoff with that ID."))?;
        }
        "add" if !value.is_empty() => {
            queue.push(InputKind::Next, value.to_owned())?;
        }
        "pause" if value.is_empty() => queue.pause(true),
        "resume" if value.is_empty() => queue.pause(false),
        "clear" if value.is_empty() => {
            if input.status().is_none()
                || super::confirm(
                    input,
                    renderer.output_mut(),
                    "Clear all pending messages? Type yes to clear.",
                )?
            {
                queue.clear()?;
            }
        }
        "edit" if !input.is_interactive() => {
            renderer.render(TerminalEvent::Error("Editing requires a terminal."))?
        }
        "remove" | "edit" => {
            let id = if value.is_empty() && action == "edit" {
                queue.snapshot().1.last().map(|item| item.id)
            } else {
                value.trim_start_matches('#').parse().ok()
            };
            if let Some(id) = id {
                if action == "remove" {
                    if queue.remove(id)?.is_some() {
                        return Ok(());
                    }
                } else if let Some(item) = queue.snapshot().1.into_iter().find(|m| m.id == id) {
                    input.prefill_prompt(item.text);
                    let PromptLine::Submitted(line) =
                        super::read_prompt(input, renderer.output_mut(), "Edit > ", false)?
                    else {
                        return Ok(());
                    };
                    let text = line.trim_end_matches(['\r', '\n']);
                    if text.trim().is_empty() || queue.edit(id, text.into())? {
                        return Ok(());
                    }
                }
            }
            renderer.render(TerminalEvent::Error(
                "Message no longer pending. See /queue.",
            ))?;
        }
        _ => renderer.render(TerminalEvent::Error(
            "/queue [add <text> | edit [id] | remove <id> | pause | resume | clear | forget <id>]",
        ))?,
    }
    Ok(())
}
