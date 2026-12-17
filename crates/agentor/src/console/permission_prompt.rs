//! Render and read permission requests from the agent.

use std::io::{self, Write};

use agentor_protocol::PermissionRequest;
use agentor_runtime::PermissionOperation;
use agentor_tui::{PromptInput, TerminalEvent, TerminalRenderer, TerminalState};

use super::confirm;

fn confirm_request(
    renderer: &mut TerminalRenderer<impl Write>,
    operation: &PermissionOperation,
) -> io::Result<()> {
    let description = match operation {
        PermissionOperation::LocalCommand {
            directory,
            program,
            args,
            execution,
        } => format!("Run in {directory:?} ({execution:?}): {program:?} {args:?}"),
        PermissionOperation::DeleteFile { directory, path } => {
            format!("Delete file {path:?} in {directory:?}")
        }
        PermissionOperation::McpTool {
            server,
            tool,
            arguments_json,
        } => format!("Call MCP {server:?}/{tool:?} with {arguments_json:?}"),
    };
    renderer.render(TerminalEvent::Result(&description))
}

/// The runtime-wide queue can include operations requested by other sessions.
pub(super) fn confirm_pending_request(
    input: &mut impl PromptInput,
    renderer: &mut TerminalRenderer<impl Write>,
    request: &PermissionRequest,
    foreground: bool,
) -> io::Result<Option<bool>> {
    renderer.render(TerminalEvent::Result(&format!(
        "Runtime permission request #{}",
        request.id.0
    )))?;
    confirm_request(renderer, &request.operation)?;
    let instruction = "Type yes to approve this operation. Any other response cancels.";
    if !foreground {
        return confirm(input, renderer.output_mut(), instruction).map(Some);
    }
    if let Some(status) = input.status() {
        status.activity(TerminalState::WaitingForApproval, None)?;
    }
    renderer.render(TerminalEvent::Result(instruction))?;
    if input.is_interactive() {
        renderer.render(TerminalEvent::Result(
            "Ctrl+B leaves the request pending in the background.",
        ))?;
    }
    let mut read = || input.read_turn_confirmation(renderer.output_mut());
    let answer = if tokio::runtime::Handle::current().runtime_flavor()
        == tokio::runtime::RuntimeFlavor::MultiThread
    {
        tokio::task::block_in_place(read)?
    } else {
        read()?
    };
    Ok(answer.map(|line| matches!(line, agentor_tui::PromptLine::Submitted(answer) if matches!(answer.as_str(), "yes\n" | "yes\r\n"))))
}
