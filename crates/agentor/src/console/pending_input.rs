//! Presentation and commands for the active conversation's editable input.
use agentor_runtime::{InputKind, PendingInput};
use agentor_tui::{PromptInput, TerminalEvent, TerminalRenderer};
use std::io::{self, Write};

pub(super) fn submit(
    text: String,
    queue: &PendingInput,
    input: &mut impl PromptInput,
    renderer: &mut TerminalRenderer<impl Write>,
) -> io::Result<()> {
    let trimmed = text.trim_start();
    let (command, argument) = trimmed
        .split_once(char::is_whitespace)
        .unwrap_or((trimmed, ""));
    if command == "/queue" {
        return manage(argument, queue, input, renderer);
    }
    if command.strip_prefix('/').is_some_and(|name| {
        !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
    }) {
        input.restore_draft(text);
        return renderer.render(TerminalEvent::Error(
            "Use /queue while working, or Ctrl+B for other commands.",
        ));
    }
    enqueue(queue, InputKind::Steer, text, input, renderer)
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
    if paused {
        rows.push("  Paused · /queue resume".into());
    }
    for item in messages.iter().take(3) {
        let label = if item.kind == InputKind::Steer {
            "↳ Pending"
        } else {
            "○ Next"
        };
        let text: String = item.text.chars().take(160).collect();
        rows.push(format!(
            "  {label} #{}  {}",
            item.id,
            text.split_whitespace().collect::<Vec<_>>().join(" ")
        ));
    }
    if messages.len() > 3 {
        rows.push(format!("  +{} more · /queue", messages.len() - 3));
    }
    status.pending_input(rows, !messages.is_empty())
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
                    item.id, item.kind, item.text
                )))?;
            }
        }
        "add" if !value.is_empty() => {
            queue.push(InputKind::Next, value.to_owned())?;
        }
        "pause" if value.is_empty() => queue.pause(true),
        "resume" if value.is_empty() => queue.pause(false),
        "clear" if value.is_empty() => queue.clear()?,
        "edit" if !input.is_interactive() => {
            renderer.render(TerminalEvent::Error("Editing requires a terminal."))?
        }
        "remove" | "edit" => {
            let id = if value.is_empty() && action == "edit" {
                queue.snapshot().1.last().map(|item| item.id)
            } else {
                value.trim_start_matches('#').parse().ok()
            };
            if let Some(id) = id
                && let Some(item) = queue.remove(id)?
            {
                if action == "edit" {
                    input.restore_draft(item.text);
                }
            } else {
                renderer.render(TerminalEvent::Error(
                    "Message no longer pending. See /queue.",
                ))?;
            }
        }
        _ => renderer.render(TerminalEvent::Error(
            "/queue [add <text> | edit [id] | remove <id> | pause | resume | clear]",
        ))?,
    }
    Ok(())
}
