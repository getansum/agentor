use std::{error::Error, io::Write};

use agentor_runtime::{PermissionMode, SessionHandle};
use agentor_tui::{TerminalEvent, TerminalRenderer};

use crate::cli::parse_mode;

pub(super) fn name(mode: PermissionMode) -> &'static str {
    match mode {
        PermissionMode::ReadOnly => "read-only",
        PermissionMode::ReadWrite => "read-write",
        PermissionMode::Bypass => "bypass",
    }
}

/// Updates both the advertised tool catalog and the policy used for dispatch.
pub(super) fn handle(
    argument: &str,
    session: &SessionHandle,
    sessions: Option<&mut agentor_runtime::interactive::InteractiveSessions>,
    output: &mut impl Write,
) -> Result<(), Box<dyn Error>> {
    let mut renderer = TerminalRenderer::new(output);
    let argument = argument.trim();
    if !argument.is_empty() {
        let Some(mode) = parse_mode(argument) else {
            return Ok(renderer.render(TerminalEvent::Error(
                "Usage: /mode [read-only|read-write|bypass]",
            ))?);
        };
        let previous = name(session.permission_policy()?.mode());
        if let Some(sessions) = sessions {
            if let Err(error) = sessions.change_mode(mode) {
                return Ok(renderer.render(TerminalEvent::Error(&error.to_string()))?);
            }
        } else {
            session.set_permission_mode(mode)?;
        }
        let next = name(session.permission_policy()?.mode());
        if previous != next {
            renderer.render(TerminalEvent::Result(&format!(
                "Mode changed · {previous} → {next}"
            )))?;
            return Ok(());
        }
    }
    renderer.render(TerminalEvent::Result(&format!(
        "Mode: {}",
        name(session.permission_policy()?.mode())
    )))?;
    Ok(())
}
