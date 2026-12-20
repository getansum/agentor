//! Render and read permission requests from the agent.

use std::io::{self, Write};

use agentor_protocol::{PermissionRequest, PermissionResponse};
use agentor_runtime::PermissionOperation;
use agentor_tui::{PromptInput, TerminalEvent, TerminalRenderer, TerminalState};

use super::read_confirmation;

fn describe_request(operation: &PermissionOperation) -> String {
    match operation {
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
    }
}

/// The runtime-wide queue can include operations requested by other sessions.
pub(super) fn confirm_pending_request(
    input: &mut impl PromptInput,
    renderer: &mut TerminalRenderer<impl Write>,
    request: &PermissionRequest,
    foreground: bool,
) -> io::Result<Option<PermissionResponse>> {
    let form = matches!(&request.operation,PermissionOperation::McpInput{request,..} if !serde_json::from_str::<serde_json::Value>(request).is_ok_and(|v|v["mode"]=="url"));
    let instruction = if form {
        "Enter a JSON object to send to this server, or leave blank to decline. Do not enter secrets."
    } else {
        "Type yes to approve this operation. Any other response cancels."
    };
    let title = format!("Runtime permission request #{}", request.id.0);
    let description = describe_request(&request.operation);
    if let Some(status) = input.status() {
        renderer.finish()?;
        status.activity(TerminalState::WaitingForApproval, None)?;
        status.approval_panel(&title, &[&description, instruction])?;
    } else {
        for text in [&*title, &description, instruction] {
            renderer.render(TerminalEvent::Result(text))?;
        }
    }
    if !foreground && !form {
        return read_confirmation(input, renderer.output_mut()).map(|yes| {
            Some(if yes {
                PermissionResponse::Approve
            } else {
                PermissionResponse::Deny
            })
        });
    }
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
