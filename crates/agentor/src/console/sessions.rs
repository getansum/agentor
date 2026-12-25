use agentor_protocol::RecordSeq;
use agentor_runtime::{application::ConfiguredSession, interactive::InteractiveSessions};
use agentor_tui::{PromptInput, TerminalEvent, TerminalRenderer};
use std::{error::Error, io::Write};

use super::catalog::{effort_name, format_efforts, parse_effort};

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
        "effort" => format!(
            "Reasoning effort changed · {}",
            effort_name(manager.current_reasoning_effort())
        ),
        "profile" => format!(
            "Profile changed · {}",
            manager.profile().unwrap_or("default")
        ),
        _ => format!("Resumed {name}"),
    };
    TerminalRenderer::new(output).render(TerminalEvent::Result(&message))?;
    Ok(())
}

pub(super) async fn handle(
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
        ("effort", "") => {
            renderer.render(TerminalEvent::Result(&format!(
                "Reasoning effort · {}",
                effort_name(manager.current_reasoning_effort())
            )))?;
            let supported = manager.current_reasoning_efforts();
            if supported.is_empty() {
                renderer.render(TerminalEvent::Result(
                    "This model does not support explicit reasoning effort levels.",
                ))?;
            } else {
                renderer.render(TerminalEvent::Result(&format!(
                    "Available: {}",
                    format_efforts(&supported)
                )))?;
            }
        }
        ("effort", value) => {
            let effort = parse_effort(value, &manager.current_reasoning_efforts())?;
            let view = super::wait_or_interrupt(manager.change_reasoning_effort(effort))
                .await?
                .ok_or("Reasoning effort change cancelled")??;
            return Ok(Some(view));
        }
        ("model", "info") => {
            let info = manager
                .model_info()
                .unwrap_or_else(|| "No current model metadata".into());
            for line in info.lines() {
                renderer.render(TerminalEvent::Result(line))?;
            }
        }
        ("model", "refresh") => {
            let failed = manager.update_models(true).join(", ");
            let note = if failed.is_empty() {
                String::new()
            } else {
                format!(" · Failed: {failed}")
            };
            renderer.render(TerminalEvent::Result(&format!(
                "Available models: {}{note}",
                manager.models().count()
            )))?;
        }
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
            if action == "model" {
                for key in manager.models() {
                    let detail = manager.model_detail(key).unwrap_or_default();
                    renderer.render(TerminalEvent::Result(&format!("  {key}  {detail}")))?;
                }
            } else {
                renderer.render(TerminalEvent::Result(&format!(
                    "Available: default {}",
                    manager.profiles().collect::<Vec<_>>().join(" ")
                )))?;
            }
        }
        ("rename", title) => {
            manager.rename(title)?;
            let entry = manager.current();
            renderer.render(TerminalEvent::Result(&format!(
                "Renamed session #{} · {}",
                entry.number, entry.title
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
                "fork" if let Ok(through) = value.parse() => {
                    manager.fork_at(manager.current().number, RecordSeq(through))?
                }
                "new" | "fork" => manager.create(value, action == "fork")?,
                "model" | "profile" => {
                    renderer.render(TerminalEvent::Divider(
                        "Checking context and adapting history… Ctrl+C to cancel.",
                    ))?;
                    super::wait_or_interrupt(async {
                        if action == "model" {
                            manager.change_model(selected).await
                        } else {
                            manager.change_profile(selected).await
                        }
                    })
                    .await?
                    .ok_or("Switch cancelled")??
                }
                _ => manager.switch(value.trim_start_matches('#').parse()?)?,
            };
            return Ok(Some(view));
        }
        _ => {
            return Err(concat!(
                "Usage: /session list | new [name] | fork [name|message] | ",
                "switch <number> | rename <name> | delete <number>"
            )
            .into());
        }
    }
    Ok(None)
}
