use agentor_runtime::{application::ConfiguredSession, interactive::InteractiveSessions};
use agentor_tui::{PromptInput, TerminalEvent, TerminalRenderer};
use std::{error::Error, io::Write};

pub(super) fn show(
    manager: &InteractiveSessions,
    command: &str,
    argument: &str,
    output: &mut impl Write,
) -> Result<(), Box<dyn Error>> {
    let entry = manager.current();
    let name = format!("#{} · {}", entry.number, entry.title);
    let action = if command == "/session" {
        argument.split_whitespace().next().unwrap_or_default()
    } else {
        command.trim_start_matches('/')
    };
    let message = match action {
        "new" => format!("Created session {name}"),
        "fork" => format!("Forked session {name}"),
        "model" => format!("Model changed · {}", manager.model().unwrap_or("default")),
        "profile" => format!(
            "Profile changed · {}",
            manager.profile().unwrap_or("default")
        ),
        _ => format!("Resumed {name}"),
    };
    TerminalRenderer::new(output).render(TerminalEvent::Result(&message))?;
    Ok(())
}

pub(super) fn handle(
    command: &str,
    argument: &str,
    manager: &mut InteractiveSessions,
    input: &mut impl PromptInput,
    output: &mut impl Write,
) -> Result<Option<ConfiguredSession>, Box<dyn Error>> {
    let (action, value) = match command {
        "/session" => argument
            .split_once(char::is_whitespace)
            .unwrap_or((argument, "")),
        "/sessions" => ("list", argument),
        "/resume" if argument.is_empty() => ("list", ""),
        "/resume" => ("switch", argument),
        _ => (&command[1..], argument),
    };
    let value = value.trim();
    let mut renderer = TerminalRenderer::new(&mut *output);
    match (action, value) {
        ("" | "list", "") => {
            let current = manager.current().number;
            for e in manager.list()? {
                let marker = if e.number == current { "›" } else { " " };
                renderer.render(TerminalEvent::Result(&format!(
                    "{marker} #{} · {}",
                    e.number, e.title
                )))?;
            }
        }
        ("model" | "profile", "") => {
            let (label, current) = if action == "model" {
                ("Model", manager.model())
            } else {
                ("Profile", manager.profile())
            };
            renderer.render(TerminalEvent::Result(&format!(
                "{label} · {}",
                current.unwrap_or("default")
            )))?;
            let options: Vec<_> = if action == "model" {
                manager.models().collect()
            } else {
                manager.profiles().collect()
            };
            TerminalRenderer::new(output).render(TerminalEvent::Result(&format!(
                "Available: default {}",
                options.join(" ")
            )))?;
        }
        ("rename", title) if !title.is_empty() => {
            manager.rename(title)?;
            renderer.render(TerminalEvent::Result(&format!(
                "Renamed session #{} · {title}",
                manager.current().number
            )))?;
        }
        ("delete", id) => {
            let number = id.trim_start_matches('#').parse()?;
            let entry = manager
                .list()?
                .into_iter()
                .find(|e| e.number == number)
                .ok_or("Unknown workspace session")?;
            if super::confirm(
                input,
                output,
                &format!(
                    "Delete session #{number} {} and its history? Type yes.",
                    entry.title
                ),
            )? {
                manager.delete(number)?;
                TerminalRenderer::new(output)
                    .render(TerminalEvent::Result(&format!("Deleted session #{number}")))?;
            }
        }
        ("new" | "fork" | "switch" | "model" | "profile", _) => {
            let selected = (value != "default").then_some(value);
            let view = match action {
                "new" | "fork" => manager.create(
                    if value.is_empty() { "Untitled" } else { value },
                    action == "fork",
                )?,
                "model" => manager.change_model(selected)?,
                "profile" => manager.change_profile(selected)?,
                _ => manager.switch(value.trim_start_matches('#').parse()?)?,
            };
            return Ok(Some(view));
        }
        _ => {
            return Err(concat!(
                "Usage: /session list | new [name] | fork [name] | ",
                "switch <number> | rename <name> | delete <number>"
            )
            .into());
        }
    }
    Ok(None)
}
