use std::{error::Error, io::Write};

use agentor_runtime::SessionHandle;

use super::{MemoryView, compaction, context, goal, help, memory};

#[cfg(test)]
#[path = "commands_tests.rs"]
mod tests;

pub(super) fn handle(
    line: &str,
    session: &SessionHandle,
    memory: Option<&MemoryView>,
    output: &mut impl Write,
) -> Result<bool, Box<dyn Error>> {
    let (command, argument) = line.split_once(char::is_whitespace).unwrap_or((line, ""));
    match command {
        "/help" => {
            help::handle(argument, output)?;
            Ok(true)
        }
        "/skills" if argument.trim().is_empty() => {
            use agentor_tui::{TerminalEvent, TerminalRenderer};
            let mut renderer = TerminalRenderer::new(output);
            match session.skills() {
                Ok(skills) => renderer.render(TerminalEvent::Result(
                    &agentor_runtime::format_skill_list(&skills),
                ))?,
                Err(error) => renderer.render(TerminalEvent::Error(&error.to_string()))?,
            }
            Ok(true)
        }
        "/goal" if argument.trim().is_empty() => {
            goal::show(session, output)?;
            Ok(true)
        }
        "/goal" if line.starts_with("/goal ") => {
            goal::set(argument.trim(), session, output)?;
            Ok(true)
        }
        "/goal-complete" | "/goal-cancel" => {
            let transition = match command {
                "/goal-complete" => goal::Transition::Complete,
                _ => goal::Transition::Cancel,
            };
            goal::transition(transition, argument, session, output)?;
            Ok(true)
        }
        "/memory" => {
            memory::show(argument.trim(), memory, output)?;
            Ok(true)
        }
        "/memory-auto" => {
            memory::automatic(argument.trim(), memory, output)?;
            Ok(true)
        }
        "/memory-add" => {
            memory::add_command(argument, memory, output)?;
            Ok(true)
        }
        "/compact" => {
            compaction::run(argument, session, output)?;
            Ok(true)
        }
        "/compact-clear" => {
            compaction::clear(argument, session, output)?;
            Ok(true)
        }
        "/tool-output" => {
            context::tool_output(session, argument, output)?;
            Ok(true)
        }
        "/context" if argument.trim().is_empty() => {
            context::show(session.context_report()?.as_ref(), output)?;
            context::team(session.runtime_usage(), output)?;
            Ok(true)
        }
        _ => Ok(false),
    }
}
