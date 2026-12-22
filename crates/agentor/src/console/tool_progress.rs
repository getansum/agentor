use std::io::{self, Write};

use agentor_protocol::{Progress, ToolSummary};
use agentor_tui::{TerminalEvent, TerminalRenderer, TerminalState, TerminalStatus};

#[derive(Default)]
pub(super) struct ToolProgress {
    active: Vec<ActiveTool>,
    /// Reasoning bytes received since the last model step ended.
    reasoning_bytes: usize,
}

struct ActiveTool {
    id: String,
    name: String,
    label: String,
    outcome: Option<(bool, String)>,
}

/// Display updates cross from the turn worker to the foreground console.
pub(super) enum Update {
    McpProgress(String),
    Steering(String),
    TextDelta(String),
    /// Provider reasoning, display only: counted per step, never printed as the answer.
    ReasoningDelta(usize),
    Compacting,
    ModelStepEnded,
    ToolStarted {
        id: String,
        name: String,
        arguments: String,
    },
    ToolFinished {
        id: String,
        ok: bool,
    },
    ToolSummary {
        id: String,
        name: String,
        outcome: Option<(bool, String)>,
    },
    Ignored,
    Error(String),
}

impl From<Progress<'_>> for Update {
    fn from(event: Progress<'_>) -> Self {
        match event {
            Progress::McpProgress(detail) => Self::McpProgress(detail.to_owned()),
            Progress::Steering(text) => Self::Steering(text.to_owned()),
            Progress::TextDelta(text) => Self::TextDelta(text.to_owned()),
            Progress::ReasoningDelta(text) => Self::ReasoningDelta(text.len()),
            Progress::Compacting => Self::Compacting,
            Progress::ModelStepEnded => Self::ModelStepEnded,
            Progress::ToolStarted {
                id,
                name,
                arguments_json,
            } => Self::ToolStarted {
                id: id.to_owned(),
                name: name.to_owned(),
                arguments: arguments_json.to_owned(),
            },
            Progress::ToolFinished { id, ok, .. } => Self::ToolFinished {
                id: id.to_owned(),
                ok,
            },
            Progress::ToolSummary { id, name, summary } => Self::ToolSummary {
                id: id.to_owned(),
                name: name.to_owned(),
                outcome: match summary {
                    ToolSummary::Error(error) => Some((false, preview(error))),
                    ToolSummary::File { status, path } => {
                        Some((true, format!("{} {}", title(status), preview(path))))
                    }
                    ToolSummary::Count { count, unit } => Some((
                        true,
                        format!("{count} {}", if count == 1 { singular(unit) } else { unit }),
                    )),
                    ToolSummary::Changes { files, lines } => {
                        Some((true, change_detail(name, files, lines)))
                    }
                    ToolSummary::Process { id, elapsed_ms } => Some((
                        true,
                        id.map_or_else(
                            || format!("{:.1}s", elapsed_ms as f64 / 1000.0),
                            |id| format!("#{id} · Started"),
                        ),
                    )),
                    ToolSummary::ProcessFailed { status, exit_code } => {
                        let detail = match (status, exit_code) {
                            ("exited", Some(code)) => format!("Exit {code}"),
                            ("exited", None) => "terminated without an exit code".into(),
                            ("timed_out", _) => "timed out".into(),
                            (status, _) => status.into(),
                        };
                        Some((false, detail))
                    }
                    ToolSummary::Done => None,
                },
            },
            Progress::ToolDetail { .. } | Progress::ToolImages { .. } => Self::Ignored,
            Progress::HistoryFailure(error) => Self::Error(error.to_owned()),
        }
    }
}

impl ToolProgress {
    pub(super) fn finish_pending(
        &mut self,
        renderer: &mut TerminalRenderer<impl Write>,
        state: &str,
    ) -> io::Result<()> {
        for tool in self.active.drain(..) {
            if tool.name == "question" && state == "waiting for answer" {
                continue;
            }
            renderer.render(TerminalEvent::Result(&format!(
                "• {} · {state}",
                tool.label
            )))?;
        }
        Ok(())
    }

    /// Retain active tools while the conversation has no terminal attached.
    pub(super) fn observe(&mut self, event: Update) {
        match event {
            Update::ToolStarted {
                id,
                name,
                arguments,
            } => self.active.push(ActiveTool {
                id,
                label: tool_label(&name, &arguments),
                name,
                outcome: None,
            }),
            Update::ToolFinished { id, .. } => self.active.retain(|tool| tool.id != id),
            Update::ToolSummary { id, outcome, .. } => {
                if let Some(tool) = self.active.iter_mut().find(|tool| tool.id == id) {
                    tool.outcome = outcome;
                }
            }
            _ => (),
        }
    }

    pub(super) fn render(
        &mut self,
        renderer: &mut TerminalRenderer<impl Write>,
        event: Update,
        status: Option<&TerminalStatus>,
    ) -> io::Result<()> {
        match (event, status) {
            (Update::McpProgress(detail), Some(status)) => {
                status.activity(TerminalState::RunningTool, Some(detail))
            }
            (Update::McpProgress(detail), None) => renderer.render(TerminalEvent::Result(&detail)),
            (Update::Steering(text), Some(status)) => {
                super::pending_input::show_delivery(status, &text)
            }
            (Update::Steering(text), None) => {
                renderer.render(TerminalEvent::Result(&format!("You › {text}")))
            }
            (Update::TextDelta(text), Some(status)) => {
                status.activity(TerminalState::Responding, None)?;
                status.markdown_delta(&text)
            }
            (Update::Compacting, _) => {
                renderer.render(TerminalEvent::Divider("Compacting history…"))
            }
            (Update::ReasoningDelta(bytes), _) => {
                self.reasoning_bytes = self.reasoning_bytes.saturating_add(bytes);
                Ok(())
            }
            (Update::ModelStepEnded, Some(status)) => {
                status.finish_markdown()?;
                if self.reasoning_bytes > 0 {
                    let chars = self.reasoning_bytes;
                    self.reasoning_bytes = 0;
                    renderer
                        .render(TerminalEvent::Result(&format!("Thinking · {chars} chars",)))?;
                }
                status.activity(TerminalState::Working, None)
            }
            (event @ Update::ToolStarted { .. }, Some(status)) => {
                self.observe(event);
                self.show_tools(status)
            }
            (Update::ToolFinished { id, ok }, Some(status)) => {
                if let Some(index) = self.active.iter().position(|tool| tool.id == id) {
                    let tool = self.active.remove(index);
                    let (success, detail) = tool.outcome.unwrap_or((ok, String::new()));
                    self.show_tools(status)?;
                    if success
                        && matches!(
                            tool.name.as_str(),
                            "tool_list"
                                | "process_wait"
                                | "agent_wait"
                                | "process_status"
                                | "agent_status"
                        )
                    {
                        return Ok(());
                    }
                    if success
                        && matches!(tool.name.as_str(), "shell" | "exec")
                        && detail.starts_with('#')
                    {
                        // The task monitor owns the active row and eventual result.
                        return Ok(());
                    }
                    let mut label = tool.label;
                    let mut detail = detail.as_str();
                    if success
                        && is_file_action(&tool.name)
                        && !detail.is_empty()
                        && !detail.starts_with('+')
                        && !detail.contains(" files")
                        && detail != "No changes"
                    {
                        label = detail.to_owned();
                        detail = "";
                    } else if success {
                        label = completed_label(&tool.name, label);
                    }
                    return status.tool_result(&label, detail, Some(success));
                }
                self.show_tools(status)
            }
            (Update::TextDelta(text), None) => renderer.render(TerminalEvent::TextDelta(&text)),
            (Update::ModelStepEnded, None) => {
                self.reasoning_bytes = 0;
                renderer.finish()
            }
            (Update::ToolStarted { name, .. }, None) => {
                renderer.render(TerminalEvent::Result(&format!("{name} …")))
            }
            (Update::ToolFinished { .. }, None) => Ok(()),
            (Update::ToolSummary { id, name, outcome }, status) => {
                if status.is_some()
                    && let Some(tool) = self.active.iter_mut().find(|tool| tool.id == id)
                {
                    tool.outcome = outcome;
                    return Ok(());
                }
                match outcome {
                    Some((true, detail)) => {
                        renderer.render(TerminalEvent::Result(&format!("{name}: {detail}")))
                    }
                    Some((false, detail)) => {
                        renderer.render(TerminalEvent::Error(&format!("{name}: {detail}")))
                    }
                    None => renderer.render(TerminalEvent::Result(&format!("{name}: done"))),
                }
            }
            (Update::Ignored, _) => Ok(()),
            (Update::Error(message), _) => renderer.render(TerminalEvent::Error(&message)),
        }
    }

    pub(super) fn show_tools(&self, status: &TerminalStatus) -> io::Result<()> {
        match self.active.as_slice() {
            [] => status.activity(TerminalState::Working, None),
            [first] => status.activity(
                TerminalState::RunningTool,
                Some(format!("  • {}", preview(&first.label))),
            ),
            [first, rest @ ..] => status.activity(
                TerminalState::RunningTools,
                Some(format!(
                    "  • {} tools · {}",
                    rest.len() + 1,
                    preview(&first.label)
                )),
            ),
        }
    }
}

fn singular(unit: &str) -> &str {
    match unit {
        "matches" => "match",
        "repositories" => "repository",
        _ => unit.strip_suffix('s').unwrap_or(unit),
    }
}

fn change_detail(name: &str, files: usize, lines: Option<(usize, usize)>) -> String {
    if files == 0 || lines == Some((0, 0)) && matches!(name, "edit" | "apply_patch") {
        return "No changes".into();
    }
    let count = if matches!(name, "apply_patch" | "apply_rename_symbol") {
        format!("{files} {}", if files == 1 { "file" } else { "files" })
    } else {
        String::new()
    };
    match lines {
        Some((added, removed)) if count.is_empty() => format!("+{added}/-{removed}"),
        Some((added, removed)) => format!("{count} · +{added}/-{removed}"),
        None => count,
    }
}

fn is_file_action(name: &str) -> bool {
    matches!(name, "write" | "edit" | "mkdir" | "delete")
}

fn completed_label(name: &str, label: String) -> String {
    let (from, to) = match name {
        "edit" => ("Edit", "Edited"),
        "write" => ("Write", "Created"),
        "apply_patch" => ("Apply patch", "Applied patch"),
        "apply_rename_symbol" => ("Rename", "Renamed"),
        "mkdir" => ("Create directory", "Created directory"),
        "move" => ("Move", "Moved"),
        "delete" => ("Delete", "Deleted"),
        "file_undo" => ("Undo changes in", "Undid changes in"),
        "file_redo" => ("Reapply changes in", "Reapplied changes in"),
        "file_restore" => ("Restore", "Restored"),
        "artifact_write" | "memory_add" => ("Save", "Saved"),
        "skill_read" | "mcp_get_prompt" => ("Load", "Loaded"),
        "web_fetch" => ("Open", "Opened"),
        "web_download" => ("Download", "Downloaded"),
        _ => return label,
    };
    label.replacen(from, to, 1)
}

fn title(text: &str) -> String {
    let mut chars = text.chars();
    chars.next().map_or_else(String::new, |ch| {
        format!("{}{}", ch.to_uppercase(), chars.as_str())
    })
}

fn tool_label(name: &str, arguments: &str) -> String {
    let Ok(fields) = serde_json::from_str::<serde_json::Map<String, serde_json::Value>>(arguments)
    else {
        return format!("{name} · arguments unavailable");
    };
    let get = |key: &str| {
        fields
            .get(key)
            .and_then(serde_json::Value::as_str)
            .map(|text| shorten(text, 96))
    };
    let path = || get("path").unwrap_or_default();
    let target = |verb: &str, value: String| {
        if value.is_empty() {
            verb.to_owned()
        } else {
            format!("{verb} {value}")
        }
    };
    let query = |key| get(key).map_or_else(String::new, |text| format!("\"{text}\""));
    let list = |key| fields.get(key).map(argument_value).unwrap_or_default();
    let id = || fields.get("id").map(argument_value).unwrap_or_default();
    let location = || match (fields.get("start_line"), fields.get("end_line")) {
        (Some(start), Some(end)) if start != end => format!("{}:{start}–{end}", path()),
        (Some(line), _) | (_, Some(line)) => format!("{}:{line}", path()),
        _ => path(),
    };
    match name {
        "read" => target("Read", location()),
        "read_batch" => {
            if let Some(paths) = fields.get("paths").and_then(serde_json::Value::as_array) {
                let count = paths.len();
                format!(
                    "Read {count} {} · {}",
                    if count == 1 { "file" } else { "files" },
                    list("paths")
                )
            } else {
                "Read files".into()
            }
        }
        "grep" => format!(
            "Search {} in {}",
            if fields
                .get("pattern")
                .is_some_and(serde_json::Value::is_array)
            {
                list("pattern")
            } else {
                query("pattern")
            },
            get("path")
                .or_else(|| get("directory"))
                .unwrap_or_else(|| ".".into())
        ),
        "glob" => target("Find", get("pattern").unwrap_or_default()),
        "write" => target("Write", path()),
        "edit" => target("Edit", path()),
        "apply_patch" => "Apply patch".into(),
        "mkdir" => target("Create directory", path()),
        "delete" => target("Delete", path()),
        "move" => format!(
            "Move {} → {}",
            path(),
            get("destination").unwrap_or_default()
        ),
        "shell" => list("script"),
        "exec" => {
            let program = get("program").unwrap_or_default();
            let program = program.rsplit(['/', '\\']).next().unwrap_or(&program);
            let args = fields.get("args").and_then(serde_json::Value::as_array);
            let mut command = program.to_owned();
            for arg in args.into_iter().flatten().take(4) {
                let arg = argument_value(arg);
                command.push(' ');
                if arg.contains(char::is_whitespace) {
                    command.push_str(&format!("{arg:?}"));
                } else {
                    command.push_str(&arg);
                }
            }
            if args.is_some_and(|args| args.len() > 4) {
                command.push_str(" …");
            }
            command
        }
        "process_status" => format!("Process #{}", id()),
        "process_output" => format!("Output for #{}", id()),
        "process_wait" => format!("Wait for #{}", id()),
        "process_stop" => format!("Stop process #{}", id()),
        "process_input" => format!("Send input to #{}", id()),
        "process_resize" => format!(
            "Resize terminal #{} · {} × {}",
            id(),
            list("columns"),
            list("rows")
        ),
        "symbols" => target("Symbols in", path()),
        "project_map" => target("Project map ·", list("paths")),
        "references" => target(
            "References from",
            get("path").map_or_else(String::new, |path| match fields.get("line") {
                Some(line) => format!("{path}:{line}"),
                None => path,
            }),
        ),
        "diagnostics" => target("Diagnostics ·", path()),
        "rename_symbol" | "apply_rename_symbol" => format!(
            "{} {} → {}",
            if name == "rename_symbol" {
                "Rename preview ·"
            } else {
                "Rename"
            },
            path(),
            list("new_name")
        ),
        "semantic_search" => target("Search", query("query")),
        "git_status" => "Git status".into(),
        "git_diff" => format!(
            "Git diff · {}",
            if fields.get("staged").and_then(serde_json::Value::as_bool) == Some(true) {
                "staged"
            } else {
                "unstaged"
            }
        ),
        "git_log" => "Git log".into(),
        "git_show" => target("Git commit", list("commit")),
        "git_worktrees" => "Git worktrees".into(),
        "file_history" => target("History ·", path()),
        "file_undo" => target("Undo changes in", path()),
        "file_redo" => target("Reapply changes in", path()),
        "file_restore" => target("Restore", path()),
        "session_goal" => match get("action").as_deref() {
            Some("checks") => "List goal checks",
            Some("start") => "Set session goal",
            Some("revise") => "Update session goal",
            Some("progress") => "Update criterion",
            Some("verify") => "Verify session goal",
            Some("complete") => "Request goal completion",
            Some("cancel") => "Cancel session goal",
            _ => "Read session goal",
        }
        .into(),
        "tool_list" => "Available tools".into(),
        "tool_search" => target(
            "Find tools ·",
            get("query").unwrap_or_else(|| list("names")),
        ),
        "skills_list" => "Available skills".into(),
        "skill_read" => target("Load skill", id()),
        "artifact_write" => target("Save artifact", id()),
        "artifact_read" => target("Read artifact", id()),
        "artifact_list" => "Artifacts".into(),
        "web_search" => target("Web search", query("query")),
        "web_fetch" => target("Open", list("url")),
        "github_search_repos" => target("GitHub search", query("query")),
        "web_download" => target("Download", list("url")),
        "memory_search" => target("Memory search", query("query")),
        "memory_add" => target("Save memory", id()),
        "agent_start" => format!("Agent {} · {}", id(), list("prompt")),
        "agent_status" => target("Agent", id()),
        "agent_wait" => target("Wait for agent", get("id").unwrap_or_else(|| list("ids"))),
        "agent_cancel" => target("Cancel agent", id()),
        "team_members" => "Team members".into(),
        "team_board" => "Team tasks".into(),
        "team_add" => target("Add task", id()),
        "team_claim" => target("Claim task", id()),
        "team_finish" => target("Finish task", id()),
        "team_send" => target(
            "Send message to",
            get("recipient").unwrap_or_else(|| list("to")),
        ),
        "team_receive" => "Receive team messages".into(),
        "question" if fields.contains_key("withdraw_id") => "Withdraw question".into(),
        "question" => "Ask a question".into(),
        "mcp_servers" => "MCP servers".into(),
        "mcp_tools" => target("MCP tools ·", list("server")),
        "mcp_resources" => target("MCP resources ·", list("server")),
        "mcp_resource_templates" => target("MCP resource templates ·", list("server")),
        "mcp_prompts" => target("MCP prompts ·", list("server")),
        "mcp_read_resource" => format!("Read MCP resource · {} · {}", list("server"), list("uri")),
        "mcp_get_prompt" => format!("Load MCP prompt · {} · {}", list("server"), list("name")),
        "mcp_call" => format!("{} › {}", list("server"), list("tool")),
        _ => generic_label(name, fields),
    }
}

fn generic_label(name: &str, fields: serde_json::Map<String, serde_json::Value>) -> String {
    let mut fields = fields.into_iter().collect::<Vec<_>>();
    fields.sort_by_key(|(key, _)| !matches!(key.as_str(), "path" | "script" | "program"));
    let omitted = fields.len().saturating_sub(3);
    let mut parts = Vec::new();
    for (key, value) in fields.into_iter().take(3) {
        let text = argument_value(&value);
        parts.push(if matches!(key.as_str(), "path" | "script" | "program") {
            text
        } else {
            format!("{}: {text}", key.replace('_', " "))
        });
    }
    if omitted > 0 {
        parts.push(format!("+{omitted} args"));
    }
    if parts.is_empty() {
        name.to_owned()
    } else {
        format!("{name} · {}", parts.join(" · "))
    }
}

fn argument_value(value: &serde_json::Value) -> String {
    match value {
        serde_json::Value::String(text) => {
            let mut lines = text.lines();
            let first = lines.next().unwrap_or_default();
            let mut display = shorten(first, 56);
            let extra = lines.count();
            if extra > 0 {
                display.push_str(&format!(" (+{extra} lines)"));
            }
            display
        }
        serde_json::Value::Array(items) => {
            let mut shown = items
                .iter()
                .take(2)
                .map(|item| match item {
                    serde_json::Value::String(text) => {
                        shorten(text.lines().next().unwrap_or_default(), 34)
                    }
                    serde_json::Value::Array(items) => format!("[{} items]", items.len()),
                    serde_json::Value::Object(fields) => format!("{{{} fields}}", fields.len()),
                    _ => item.to_string(),
                })
                .collect::<Vec<_>>();
            if items.len() > 2 {
                shown.push(format!("+{} more", items.len() - 2));
            }
            if shown.is_empty() {
                "[]".into()
            } else {
                shown.join(", ")
            }
        }
        serde_json::Value::Object(fields) => format!("{{{} fields}}", fields.len()),
        _ => value.to_string(),
    }
}

fn shorten(text: &str, limit: usize) -> String {
    let mut chars = text.chars();
    let mut result: String = chars.by_ref().take(limit).collect();
    if chars.next().is_some() {
        result.push('…');
    }
    result
}

fn preview(text: &str) -> String {
    shorten(text, 160)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn goal_checks_have_a_distinct_label() {
        assert_eq!(
            tool_label("session_goal", r#"{"action":"get"}"#),
            "Read session goal"
        );
        assert_eq!(
            tool_label("session_goal", r#"{"action":"checks","id":1}"#),
            "List goal checks"
        );
    }

    #[test]
    fn tool_labels_show_paths_and_commands_without_json_wrappers() {
        assert_eq!(
            tool_label(
                "edit",
                r#"{"path":"src/lib.rs","snapshot_id":"abc","changes":[{"old":"x","new":"y"}]}"#
            ),
            "Edit src/lib.rs"
        );
        assert_eq!(
            tool_label("read", r#"{"path":"docs/terminal.md"}"#),
            "Read docs/terminal.md"
        );
        assert_eq!(
            tool_label("exec", r#"{"args":["test","--locked"],"program":"cargo"}"#),
            "cargo test --locked"
        );
        assert_eq!(tool_label("tool_list", "{}"), "Available tools");
        assert_eq!(
            tool_label("read_batch", r#"{"paths":["a.rs","b.rs","c.rs","d.rs"]}"#),
            "Read 4 files · a.rs, b.rs, +2 more"
        );
        assert_eq!(
            tool_label("shell", r#"{"script":"cargo test\nnext command"}"#),
            "cargo test (+1 lines)"
        );
    }
}
