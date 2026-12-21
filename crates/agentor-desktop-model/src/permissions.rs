//! Runtime snapshots own request lifetime; decisions always name the displayed request.
use agentor_protocol::{
    CommandExecution, PathAccess, PermissionOperation, PermissionRequest, PermissionRequestId,
    PermissionResponse,
};
use serde_json::Value;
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
        let (current, operation, _) = self.current()?;
        if let PermissionResponse::Remember { scope, .. } = &response
            && !matches!(operation, PermissionOperation::ExternalPaths { scopes, .. } if scopes.contains(scope))
        {
            return None;
        }
        if current != id {
            return None;
        }
        self.pending.remove(&id);
        self.answered.insert(id);
        Some(Event { id, response })
    }
}

// URL elicitations need consent only; form elicitations require a JSON object.
pub fn form_schema(op: &PermissionOperation) -> Option<Value> {
    let PermissionOperation::McpInput { request, .. } = op else {
        return None;
    };
    let data = serde_json::from_str::<Value>(request).unwrap_or_default();
    (data["mode"] != "url").then(|| data["requestedSchema"].clone())
}

pub fn valid_answer(schema: &Value, text: &str) -> bool {
    let Ok(Value::Object(fields)) = serde_json::from_str(text) else {
        return false;
    };
    fields
        .keys()
        .all(|key| schema["properties"].get(key).is_some())
        && schema["required"].as_array().is_none_or(|keys| {
            keys.iter()
                .all(|key| key.as_str().is_some_and(|k| fields.contains_key(k)))
        })
}

pub struct Prompt {
    pub title: &'static str,
    pub context: String,
    pub target: String,
    pub action: &'static str,
}

// Keep argument boundaries and escaped control characters visible, including on non-UTF-8 paths.
pub fn display_arg(arg: &std::ffi::OsStr) -> String {
    match arg.to_str() {
        Some(s)
            if !s.is_empty()
                && s.chars()
                    .all(|c| c.is_alphanumeric() || "-._/:@".contains(c)) =>
        {
            s.to_owned()
        }
        _ => format!("{arg:?}"),
    }
}

// Describe simple fields directly, but never hide constraints from more complex schemas.
fn response_fields(schema: &Value) -> String {
    let fallback = || format!("Response schema: {schema}");
    let Some(properties) = schema["properties"].as_object() else {
        return fallback();
    };
    if properties.is_empty()
        || schema.as_object().is_none_or(|obj| {
            obj.keys()
                .any(|k| !matches!(k.as_str(), "type" | "properties" | "required"))
        })
        || (!schema["type"].is_null() && schema["type"] != "object")
        || schema["required"].as_array().is_some_and(|keys| {
            keys.iter()
                .any(|k| k.as_str().is_none_or(|key| !properties.contains_key(key)))
        })
    {
        return fallback();
    }
    let mut lines = Vec::new();
    for (name, field) in properties {
        let Some(kind) = field["type"].as_str() else {
            return fallback();
        };
        if field.as_object().is_none_or(|obj| obj.len() != 1)
            || !matches!(kind, "string" | "boolean" | "integer" | "number")
        {
            return fallback();
        }
        let required = schema["required"]
            .as_array()
            .is_some_and(|keys| keys.iter().any(|key| key == name.as_str()));
        let status = if required { "required" } else { "optional" };
        lines.push(format!("{name:?} · {kind} · {status}"));
    }
    lines.join("\n")
}

pub fn prompt(op: &PermissionOperation) -> Prompt {
    use PermissionOperation::*;
    match op {
        ExternalPaths {
            tool,
            paths,
            access,
            ..
        } => Prompt {
            title: match access {
                PathAccess::Read => "Read outside the workspace?",
                PathAccess::Write => "Write outside the workspace?",
            },
            context: format!(
                "Tool: {tool:?} · {} {}",
                paths.len(),
                if paths.len() == 1 { "path" } else { "paths" }
            ),
            target: paths
                .iter()
                .map(|path| display_arg(path.as_os_str()))
                .collect::<Vec<_>>()
                .join("\n"),
            action: "Allow once",
        },
        DeleteFile { directory, path } => Prompt {
            title: "Delete this file?",
            context: format!("Working directory: {}", display_arg(directory.as_os_str())),
            target: display_arg(path.as_os_str()),
            action: "Delete file",
        },
        LocalCommand {
            directory,
            program,
            args,
            execution,
        } => Prompt {
            title: match execution {
                CommandExecution::Foreground => "Run this command in the foreground?",
                CommandExecution::Background => "Run this command in the background?",
                CommandExecution::Terminal => "Run this command in a terminal?",
            },
            context: format!("Working directory: {}", display_arg(directory.as_os_str())),
            target: std::iter::once(program.as_os_str())
                .chain(args.iter().map(|a| a.as_os_str()))
                .map(display_arg)
                .collect::<Vec<_>>()
                .join(" "),
            action: "Run once",
        },
        McpInput { server, request } => {
            let data = serde_json::from_str::<Value>(request).unwrap_or_default();
            let url = data["mode"] == "url";
            let target = match (data["message"].as_str(), url) {
                (Some(message), true) if data["url"].is_string() => {
                    format!("{message:?}\nURL: {}", data["url"])
                }
                (Some(message), false) if data["requestedSchema"].is_object() => {
                    format!("{message:?}\n{}", response_fields(&data["requestedSchema"]))
                }
                _ => request.clone(),
            };
            Prompt {
                title: if url {
                    "Accept this URL request?"
                } else {
                    "Send your answer to the server?"
                },
                context: if url {
                    format!(
                        "MCP server {server:?} will receive your consent. The link won’t open automatically."
                    )
                } else {
                    format!("MCP server: {server:?}")
                },
                target,
                action: if url { "Accept once" } else { "Send answer" },
            }
        }
        McpSampling { server, request } => Prompt {
            title: "Generate and share a reply?",
            context: format!("MCP server {server:?} will receive the model name and reply."),
            target: request.clone(),
            action: "Generate once",
        },
        McpTool {
            server,
            tool,
            arguments_json,
        } => Prompt {
            title: "Run this server tool?",
            context: format!("MCP server {server:?} will run {tool:?} with these arguments:"),
            target: arguments_json.clone(),
            action: "Run once",
        },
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
                access: agentor_protocol::PathAccess::Read,
                scopes: vec![agentor_protocol::PathScope {
                    path: "/shared".into(),
                    recursive: true,
                }],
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
    fn command_shows_distinct_arguments_and_execution_mode() {
        let prompt = super::prompt(&super::PermissionOperation::LocalCommand {
            directory: "project".into(),
            program: "tool".into(),
            args: vec!["one two".into(), "".into(), "a\nb".into()],
            execution: super::CommandExecution::Background,
        });
        assert!(prompt.title.contains("background"));
        assert_eq!(prompt.target, r#"tool "one two" "" "a\nb""#);
    }

    #[test]
    fn url_consent_is_not_a_form_or_a_navigation_action() {
        let op = super::PermissionOperation::McpInput {
            server: "issues".into(),
            request: r#"{"mode":"url","message":"Sign in","url":"https://example.org"}"#.into(),
        };
        assert!(super::form_schema(&op).is_none());
        let prompt = super::prompt(&op);
        assert_eq!(prompt.action, "Accept once");
        assert!(prompt.target.contains("https://example.org"));
    }

    #[test]
    fn remember_only_offered_scopes() {
        let mut queue = Queue::default();
        queue.sync(example());
        let remember = |path: &str| PermissionResponse::Remember {
            scope: agentor_protocol::PathScope {
                path: path.into(),
                recursive: true,
            },
            allow: false,
        };
        let id = PermissionRequestId(1);
        assert!(queue.decide(id, remember("/")).is_none());
        assert_eq!(
            queue.decide(id, remember("/shared")).unwrap().response,
            remember("/shared")
        );
        assert!(
            queue
                .decide(PermissionRequestId(2), remember("/shared"))
                .is_none()
        );
    }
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
