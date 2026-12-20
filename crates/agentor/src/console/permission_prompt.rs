//! Render and read permission requests from the agent.

use std::io::{self, Write};

use agentor_protocol::{PathScope, PermissionRequest, PermissionResponse};
use agentor_runtime::PermissionOperation;
use agentor_tui::{PromptInput, TerminalEvent, TerminalRenderer, TerminalState};

use super::{path_rules, read_prompt};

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
        PermissionOperation::ExternalPaths {
            tool,
            paths,
            access,
            scopes,
        } => {
            let mut text = format!("Allow {tool:?} external {access} access? {paths:?}");
            for (i, scope) in scopes.iter().enumerate() {
                text.push_str(&format!(
                    "\n  {}. {}",
                    i + 1,
                    path_rules::describe_scope(scope)
                ));
            }
            text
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
    let scopes = match &request.operation {
        PermissionOperation::ExternalPaths { scopes, .. } => scopes.as_slice(),
        _ => &[],
    };
    let instruction = if !scopes.is_empty() {
        "Type yes to allow once, or allow N / deny N to save rule N for this project. Trees include all descendants. Anything else denies once. Manage with /permissions."
    } else if form {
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
    let answer = if !foreground && !form {
        let prompt = if input.is_interactive() {
            "Confirm > "
        } else {
            ""
        };
        Some(read_prompt(input, renderer.output_mut(), prompt, false)?)
    } else {
        let mut read = || input.read_turn_confirmation(renderer.output_mut());
        if tokio::runtime::Handle::current().runtime_flavor()
            == tokio::runtime::RuntimeFlavor::MultiThread
        {
            tokio::task::block_in_place(read)?
        } else {
            read()?
        }
    };
    Ok(answer.map(|line| match line {
        agentor_tui::PromptLine::Submitted(answer) if form && !answer.trim().is_empty() => {
            PermissionResponse::Input(answer)
        }
        agentor_tui::PromptLine::Submitted(answer) if !form => decision(&answer, scopes),
        _ => PermissionResponse::Deny,
    }))
}

fn decision(answer: &str, scopes: &[PathScope]) -> PermissionResponse {
    let Some(line) = answer
        .strip_suffix("\r\n")
        .or_else(|| answer.strip_suffix('\n'))
    else {
        return PermissionResponse::Deny;
    };
    if line == "yes" {
        return PermissionResponse::Approve;
    }
    let Some((action @ ("allow" | "deny"), number)) = line.split_once(' ') else {
        return PermissionResponse::Deny;
    };
    let scope = number
        .parse::<usize>()
        .ok()
        .and_then(|n| n.checked_sub(1))
        .and_then(|i| scopes.get(i));
    match scope {
        Some(scope) => PermissionResponse::Remember {
            scope: scope.clone(),
            allow: action == "allow",
        },
        None => PermissionResponse::Deny,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use agentor_protocol::{PathAccess, PermissionRequestId};

    #[tokio::test]
    async fn foreground_and_background_can_save_only_offered_scopes() -> io::Result<()> {
        let file = PathScope {
            path: "/shared/docs/a.txt".into(),
            recursive: false,
        };
        let tree = PathScope {
            path: "/shared".into(),
            recursive: true,
        };
        let request = PermissionRequest {
            id: PermissionRequestId(1),
            owner: None,
            operation: PermissionOperation::ExternalPaths {
                tool: "read".into(),
                paths: vec![file.path.clone()],
                access: PathAccess::Read,
                scopes: vec![file.clone(), tree.clone()],
            },
        };
        for (foreground, answer, scope, allow) in [
            (true, "allow 2\n", tree, true),
            (false, "deny 1\r\n", file, false),
        ] {
            let mut output = Vec::new();
            let response = confirm_pending_request(
                &mut io::Cursor::new(answer),
                &mut TerminalRenderer::new(&mut output),
                &request,
                foreground,
            )?;
            assert_eq!(
                response,
                Some(PermissionResponse::Remember { scope, allow })
            );
            let output = String::from_utf8_lossy(&output);
            assert!(output.contains("1. file") && output.contains("2. tree"));
            assert!(output.contains("/permissions"));
        }
        Ok(())
    }

    #[test]
    fn once_and_invalid_answers_never_save_rules() {
        let scopes = [PathScope {
            path: "/shared".into(),
            recursive: true,
        }];
        assert_eq!(decision("yes\n", &scopes), PermissionResponse::Approve);
        assert_eq!(decision("allow 1\n", &[]), PermissionResponse::Deny);
        for answer in [
            "",
            "no\n",
            "allow 0\n",
            "allow 2\n",
            "allow 1",
            "deny 1\nyes\n",
            "allow /\n",
        ] {
            assert_eq!(decision(answer, &scopes), PermissionResponse::Deny);
        }
    }
}
