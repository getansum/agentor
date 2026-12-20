//! Render and read permission requests from the agent.

use std::io::{self, Write};

use agentor_protocol::{PermissionRequest, PermissionResponse};
use agentor_runtime::PermissionOperation;
use agentor_tui::{PromptInput, TerminalEvent, TerminalRenderer, TerminalState};

use super::confirm;

fn confirm_request(
    renderer: &mut TerminalRenderer<impl Write>,
    operation: &PermissionOperation,
) -> io::Result<()> {
    let description = match operation {
        PermissionOperation::McpInput { server, request } => {
            format!("MCP input requested by {server:?}: {request}")
        }
        PermissionOperation::McpSampling { server, request } => {
            format!("Allow {server:?} to use the current model and receive its answer? {request}")
        }
        PermissionOperation::LocalCommand {
            directory,
            program,
            args,
            execution,
        } => format!("Run in {directory:?} ({execution:?}): {program:?} {args:?}"),
        PermissionOperation::ExternalPaths { tool, paths } => {
            format!("Allow {tool:?} to access external paths once? {paths:?}")
        }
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
) -> io::Result<Option<PermissionResponse>> {
    renderer.render(TerminalEvent::Result(&format!(
        "Runtime permission request #{}",
        request.id.0
    )))?;
    confirm_request(renderer, &request.operation)?;
    let form = matches!(&request.operation,PermissionOperation::McpInput{request,..} if !serde_json::from_str::<serde_json::Value>(request).is_ok_and(|v|v["mode"]=="url"));
    let instruction = if form {
        "Enter a JSON object to send to this server, or leave blank to decline. Do not enter secrets."
    } else {
        "Type yes to approve this operation. Any other response cancels."
    };
    if !foreground && !form {
        return confirm(input, renderer.output_mut(), instruction).map(|yes| {
            Some(if yes {
                PermissionResponse::Approve
            } else {
                PermissionResponse::Deny
            })
        });
    }
    if let Some(status) = input.status() {
        status.activity(TerminalState::WaitingForApproval, None)?;
    }
    renderer.render(TerminalEvent::Result(instruction))?;
    let mut read = || input.read_turn_confirmation(renderer.output_mut());
    let answer = if tokio::runtime::Handle::current().runtime_flavor()
        == tokio::runtime::RuntimeFlavor::MultiThread
    {
        tokio::task::block_in_place(read)?
    } else {
        read()?
    };
    Ok(answer.map(|line| match line {
        agentor_tui::PromptLine::Submitted(answer) if form && !answer.trim().is_empty() => {
            PermissionResponse::Input(answer)
        }
        agentor_tui::PromptLine::Submitted(answer)
            if !form && matches!(answer.as_str(), "yes\n" | "yes\r\n") =>
        {
            PermissionResponse::Approve
        }
        _ => PermissionResponse::Deny,
    }))
}
