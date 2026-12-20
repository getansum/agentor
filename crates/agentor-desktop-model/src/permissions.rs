//! Runtime snapshots own request lifetime; decisions always name the displayed request.
use agentor_protocol::{
    CommandExecution, PermissionOperation, PermissionRequest, PermissionRequestId,
    PermissionResponse,
};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Event {
    pub id: PermissionRequestId,
    pub response: PermissionResponse,
}

#[derive(Default)]
pub struct Queue {
    pending: BTreeMap<PermissionRequestId, PermissionOperation>,
    answered: BTreeSet<PermissionRequestId>,
}

impl Queue {
    pub fn sync(&mut self, requests: Vec<PermissionRequest>) {
        self.pending = requests.into_iter().map(|r| (r.id, r.operation)).collect();
        // A snapshot in flight may still include an already answered request.
        self.answered.retain(|id| self.pending.remove(id).is_some());
    }

    pub fn current(&self) -> Option<(PermissionRequestId, &PermissionOperation, usize)> {
        self.pending
            .first_key_value()
            .map(|(&id, op)| (id, op, self.pending.len()))
    }

    pub fn decide(
        &mut self,
        id: PermissionRequestId,
        response: PermissionResponse,
    ) -> Option<Event> {
        if self.current()?.0 != id {
            return None;
        }
        self.pending.remove(&id);
        self.answered.insert(id);
        Some(Event { id, response })
    }
}

pub fn details(op: &PermissionOperation) -> String {
    use PermissionOperation::*;
    match op {
        ExternalPaths { tool, paths } => {
            let mut text = format!("Tool: {tool:?}\nExternal paths:");
            for path in paths {
                use std::fmt::Write;
                let _ = write!(text, "\n{path:?}");
            }
            text
        }
        DeleteFile { directory, path } => {
            format!("Delete file: {path:?}\nWorking directory: {directory:?}")
        }
        LocalCommand {
            directory,
            program,
            args,
            execution,
        } => {
            let mode = match execution {
                CommandExecution::Foreground => "foreground",
                CommandExecution::Background => "background",
                CommandExecution::Terminal => "terminal",
            };
            let arguments = args
                .iter()
                .map(|a| format!("{a:?}"))
                .collect::<Vec<_>>()
                .join(" ");
            format!(
                "Run command ({mode}): {program:?} {arguments}\nWorking directory: {directory:?}"
            )
        }
        McpInput { server, request } => format!("MCP server {server:?} requests input\n{request}"),
        McpSampling { server, request } => {
            format!("Generate a model response for MCP server {server:?}\n{request}")
        }
        McpTool {
            server,
            tool,
            arguments_json,
        } => format!("Run MCP tool {tool:?} on {server:?}\nArguments: {arguments_json}"),
    }
}

pub fn example() -> Vec<PermissionRequest> {
    let request = r#"{
        "message":"Which project?",
        "requestedSchema":{"properties":{"project":{"type":"string"}},"required":["project"]}
    }"#;
    vec![
        PermissionRequest {
            id: PermissionRequestId(1),
            owner: None,
            operation: PermissionOperation::ExternalPaths {
                tool: "read_batch".into(),
                paths: vec![
                    "/shared/Project notes.md".into(),
                    "/shared/reports/summary.md".into(),
                ],
            },
        },
        PermissionRequest {
            id: PermissionRequestId(2),
            owner: None,
            operation: PermissionOperation::McpInput {
                server: "issues".into(),
                request: request.into(),
            },
        },
        PermissionRequest {
            id: PermissionRequestId(3),
            owner: None,
            operation: PermissionOperation::LocalCommand {
                directory: "project".into(),
                program: "cargo".into(),
                args: vec!["test".into()],
                execution: CommandExecution::Foreground,
            },
        },
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn stale_clicks_and_snapshots_cannot_answer_another_request() {
        let mut queue = Queue::default();
        let mut requests = example();
        requests.reverse();
        queue.sync(requests);
        let id = PermissionRequestId(1);
        assert!(
            queue
                .decide(PermissionRequestId(2), PermissionResponse::Approve)
                .is_none()
        );
        assert_eq!(
            queue.decide(id, PermissionResponse::Deny),
            Some(Event {
                id,
                response: PermissionResponse::Deny
            })
        );
        queue.sync(example());
        assert!(queue.decide(id, PermissionResponse::Approve).is_none());
        assert_eq!(queue.current().map(|x| x.0), Some(PermissionRequestId(2)));
        queue.sync(vec![]);
        assert!(queue.current().is_none());
    }
}
