//! Compact action and subject for both live and restored calls. Never split a
//! formatted journal label: it can contain process IDs or user-supplied separators.
use super::{Props, Value};

pub struct Strip {
    pub action: String,
    pub subject: String,
    pub command: bool,
}

impl Strip {
    pub fn subject_parts(&self, name: &str) -> (String, Option<String>) {
        if matches!(
            name,
            "read"
                | "edit"
                | "write"
                | "delete"
                | "mkdir"
                | "view_image"
                | "symbols"
                | "definitions"
                | "references"
                | "diagnostics"
                | "file_history"
                | "file_restore"
                | "file_undo"
                | "file_redo"
        ) && let Some((folder, file)) = self.subject.rsplit_once(['/', '\\'])
            && !file.is_empty()
        {
            return (file.into(), Some(self.subject[..=folder.len()].into()));
        }
        (self.subject.clone(), None)
    }
    pub fn new(name: &str, arguments: &str) -> Self {
        let args: Value = serde_json::from_str(arguments).unwrap_or_default();
        let text = |key: &str| args[key].as_str().unwrap_or_default();
        let many = |key: &str| {
            let Some(values) = args[key].as_array() else {
                return text(key).to_owned();
            };
            let first = values
                .first()
                .and_then(|v| v.as_str().or_else(|| v["path"].as_str()))
                .unwrap_or_default();
            if values.len() > 1 {
                format!("{first}  +{}", values.len() - 1)
            } else {
                first.into()
            }
        };
        let pair = |a: &str, b: &str| {
            [a, b]
                .into_iter()
                .filter(|s| !s.is_empty())
                .collect::<Vec<_>>()
                .join(" → ")
        };
        let (action, subject) = match name {
            "shell" => ("Run", text("script").into()),
            "exec" => {
                let argv = std::iter::once(text("program")).chain(
                    args["args"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(Value::as_str),
                );
                (
                    "Run",
                    argv.map(|arg| {
                        if arg.is_empty() || arg.contains(char::is_whitespace) {
                            format!("{arg:?}")
                        } else {
                            arg.into()
                        }
                    })
                    .collect::<Vec<_>>()
                    .join(" "),
                )
            }
            "read" => ("Read", text("path").into()),
            "read_batch" => ("Read", many("paths")),
            "move" => ("Move", pair(text("path"), text("destination"))),
            "apply_patch" => ("Patch", many("files")),
            "edit" => ("Edit", text("path").into()),
            "write" => ("Write", text("path").into()),
            "grep" => ("Search", many("pattern")),
            "glob" => ("Find files", many("pattern")),
            "project_map" => ("Map", many("paths")),
            "symbols" => ("Symbols", text("path").into()),
            "web_search" => ("Web", text("query").into()),
            "github_search_repos" => ("GitHub", text("query").into()),
            "web_fetch" => ("Fetch", text("url").into()),
            "web_download" => ("Download", text("url").into()),
            "question" if args["withdraw_id"].is_null() => ("Ask", text("question").into()),
            "agent_start" => ("Delegate", text("prompt").into()),
            "team_send" if args["recipient"].is_string() => ("Message", text("recipient").into()),
            "team_send" => ("Message", text("to").into()),
            "team_add" => ("Assign", text("expected_result").into()),
            "memory_add" => ("Remember", text("text").into()),
            "memory_search" => ("Recall", text("query").into()),
            "tool_search" => (
                "Find tools",
                if text("query").is_empty() {
                    many("names")
                } else {
                    text("query").into()
                },
            ),
            "mcp_call" => ("Call", pair(text("server"), text("name"))),
            _ => {
                let props = Props::new(name, arguments);
                let subject = [
                    "path",
                    "paths",
                    "query",
                    "url",
                    "uri",
                    "new_name",
                    "outcome",
                    "title",
                    "item",
                    "server",
                    "name",
                    "ref",
                    "revision_name",
                ]
                .into_iter()
                .map(many)
                .find(|s| !s.is_empty())
                .or_else(|| {
                    props
                        .fields
                        .into_iter()
                        .find(|f| {
                            matches!(
                                f.label.as_str(),
                                "Agent"
                                    | "Agents"
                                    | "Skill"
                                    | "Artifact"
                                    | "Commit"
                                    | "Branch"
                                    | "Find"
                            )
                        })
                        .map(|f| f.value)
                })
                .unwrap_or_default();
                return Self {
                    action: props.action,
                    subject: compact(&subject),
                    command: false,
                };
            }
        };
        Self {
            action: action.into(),
            subject: compact(&subject),
            command: matches!(name, "shell" | "exec"),
        }
    }
}
fn compact(text: &str) -> String {
    let mut chars = text.chars();
    let mut line = chars
        .by_ref()
        .take(180)
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    if chars.next().is_some() {
        line.push('…');
    }
    line
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn subjects_are_user_content_not_ids() {
        for (name, args, subject) in [
            (
                "exec",
                r#"{"program":"cargo","args":["test","two words"]}"#,
                "cargo test \"two words\"",
            ),
            (
                "shell",
                r#"{"script":"cargo test","background":true}"#,
                "cargo test",
            ),
            ("process_wait", r#"{"id":17}"#, ""),
            (
                "apply_patch",
                r#"{"files":[{"path":"one"},{"path":"two"}]}"#,
                "one  +1",
            ),
            (
                "grep",
                r#"{"pattern":"needle","directory":"src"}"#,
                "needle",
            ),
            ("question", r#"{"question":"Where?"}"#, "Where?"),
        ] {
            assert_eq!(Strip::new(name, args).subject, compact(subject));
        }
    }
}
