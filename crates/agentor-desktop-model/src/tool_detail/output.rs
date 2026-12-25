//! Dispatch by result semantics, never by arbitrary response keys.
use super::{changes, collab, external, repository, sources, terminal};
use agentor_protocol::ToolEntry;
use serde_json::Value;

pub enum Detail {
    Terminal(terminal::Terminal),
    Changes(changes::Changes),
    Sources(sources::Sources),
    Sections(Vec<Block>),
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Style {
    Text,
    Code,
    Added,
    Removed,
    Warning,
    Heading,
    Item,
    Quote,
    Success,
    Empty,
    Link,
}
#[derive(Debug, PartialEq, Eq)]
pub struct Block {
    pub label: String,
    pub body: String,
    pub style: Style,
}
impl Block {
    pub(crate) fn new(style: Style, label: impl Into<String>, body: impl Into<String>) -> Self {
        Self {
            style,
            label: label.into(),
            body: body.into(),
        }
    }
}
pub fn project(tool: &ToolEntry, live: Option<[&str; 2]>, running: bool) -> Detail {
    use Style::*;
    let name = tool.name.as_str();
    if matches!(name, "shell" | "exec") || name.starts_with("process_") {
        return Detail::Terminal(terminal::project(tool, live, running));
    }
    let args = &tool.arguments;
    let raw = tool.output().trim();
    if running
        && raw.is_empty()
        && tool.diff().is_none()
        && !matches!(name, "edit" | "apply_patch" | "write" | "question")
    {
        return Detail::Sections(vec![Block::new(Empty, "", "Waiting for output…")]);
    }
    let data: Value = match serde_json::from_str(raw) {
        Ok(v) => v,
        Err(_) if tool.diff().is_some() && raw.starts_with(['{', '[']) => Value::Null,
        Err(_) if raw.starts_with(['{', '[']) => {
            return Detail::Sections(vec![Block::new(
                Warning,
                "",
                "Only part of the result was saved.",
            )]);
        }
        Err(_) => Value::String(raw.into()),
    };
    let mut out = match name {
        "edit"
        | "apply_patch"
        | "write"
        | "git_show"
        | "git_diff"
        | "apply_rename_symbol"
        | "file_restore"
        | "file_undo"
        | "file_redo"
        | "delete"
            if tool.diff().is_some() || name != "delete" =>
        {
            return Detail::Changes(changes::project(tool, args, &data));
        }
        "agent_diff" => return Detail::Changes(changes::review(args, &data)),
        "read" | "read_batch" | "glob" | "grep" | "symbols" | "project_map" | "semantic_search"
        | "definitions" | "references" | "diagnostics" | "rename_symbol" => {
            return Detail::Sources(sources::project(tool, args, &data));
        }
        "question" | "session_goal" | "memory_add" | "memory_search" => {
            collab::project(tool, args, &data)
        }
        n if n.starts_with("agent_") || n.starts_with("team_") => {
            collab::project(tool, args, &data)
        }
        "git_log" | "git_worktrees" | "git_status" | "file_history" | "move" | "delete"
        | "mkdir" | "view_image" => repository::project(name, args, &data),
        _ => external::project(tool, args, &data),
    };
    for key in ["error", "warning", "history_error", "hint"] {
        if let Some(text) = data[key].as_str().or_else(|| data[key]["message"].as_str())
            && !text.is_empty()
            && !out.iter().any(|b| b.body == text)
        {
            out.push(Block::new(Warning, "", text));
        }
    }
    if out.is_empty() {
        let text = data
            .as_str()
            .or_else(|| {
                ["message", "summary", "text", "content", "result"]
                    .iter()
                    .find_map(|k| data[*k].as_str().or_else(|| data[*k]["message"].as_str()))
            })
            .filter(|s| !s.is_empty());
        out.push(match text {
            Some(s) => Block::new(Text, "", s),
            None => Block::new(
                Empty,
                "",
                if running {
                    "Waiting for output…"
                } else if raw.is_empty() {
                    "No recorded output"
                } else {
                    "No additional output"
                },
            ),
        });
    }
    if data["truncated"] == true || data.get("next_offset").is_some_and(|v| !v.is_null()) {
        out.push(Block::new(Empty, "", "Showing part of the result."));
    }
    Detail::Sections(out)
}
#[cfg(test)]
pub(super) fn fixture(name: &str, args: &str, raw: &str) -> ToolEntry {
    let view = crate::fixtures::Conversation::default()
        .call("call", name, serde_json::from_str(args).unwrap())
        .result("call", true, raw)
        .view(agentor_protocol::SessionPhase::Idle);
    crate::conversation::Tool::new(&view.transcript.entries()[0])
        .map(|tool| (*tool).clone())
        .unwrap()
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn unknown_and_partial_payloads_stay_out_of_chat() {
        for raw in [
            r#"{"result":{"message":"ok","snapshot_id":"private"}}"#,
            r#"{"secret":"private"#,
        ] {
            let Detail::Sections(rows) = project(&fixture("custom", "{}", raw), None, false) else {
                panic!()
            };
            assert!(!format!("{rows:?}").contains("private"));
        }
    }
}
