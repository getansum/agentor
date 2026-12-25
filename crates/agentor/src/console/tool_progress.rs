//! Paints a running turn from the records it writes.

use std::io::{self, Write};

use agentor_protocol::{
    DialoguePayload, ModelPayload, Payload, Record, TimelineUpdate, ToolEntry, ToolStatus,
    ToolSummary, ToolsPayload, Transcript, TranscriptEntry, TranscriptItem, TurnActivity,
    TurnOutcome, TurnPayload,
};
use agentor_tui::{TerminalEvent, TerminalRenderer, TerminalState, TerminalStatus};
use serde_json::Value;

/// What the terminal shows of the followed turn. The transcript starts where
/// the console began to follow the session.
#[derive(Default)]
pub(super) struct ToolProgress {
    transcript: Transcript,
    activity: Option<TurnActivity>,
}

impl ToolProgress {
    /// Keeps up with a conversation that has no terminal attached.
    pub(super) fn observe(&mut self, update: TimelineUpdate) {
        match update {
            TimelineUpdate::Timeline(timeline) => {
                for record in &timeline.records {
                    self.transcript.apply(record);
                }
                self.activity = timeline.state.activity;
            }
            TimelineUpdate::Record(record) => self.transcript.apply(&record),
            TimelineUpdate::State(state) => self.activity = state.activity,
        }
    }

    pub(super) fn render(
        &mut self,
        renderer: &mut TerminalRenderer<impl Write>,
        update: TimelineUpdate,
        status: Option<&TerminalStatus>,
    ) -> io::Result<()> {
        let activity = match update {
            TimelineUpdate::Record(record) => return self.record(renderer, &record, status),
            TimelineUpdate::Timeline(timeline) => {
                for record in &timeline.records {
                    self.record(renderer, record, status)?;
                }
                timeline.state.activity
            }
            TimelineUpdate::State(state) => state.activity,
        };
        if activity == self.activity {
            return Ok(());
        }
        self.activity = activity;
        match (&self.activity, status) {
            (Some(TurnActivity::Compacting), _) => {
                renderer.render(TerminalEvent::Divider("Compacting history…"))
            }
            (Some(TurnActivity::McpProgress { message }), Some(status)) => {
                status.activity(TerminalState::RunningTool, Some(message.clone()))
            }
            (Some(TurnActivity::McpProgress { message }), None) => {
                renderer.render(TerminalEvent::Result(message))
            }
            (None, Some(status)) => self.show_tools(status),
            (None, None) => Ok(()),
        }
    }

    fn record(
        &mut self,
        renderer: &mut TerminalRenderer<impl Write>,
        record: &Record,
        status: Option<&TerminalStatus>,
    ) -> io::Result<()> {
        if record.session.seq <= self.transcript.head() {
            return Ok(());
        }
        let writing = self.transcript.streaming().is_some();
        if let Payload::Turn(TurnPayload::Ended(ended)) = &record.payload {
            if writing {
                finish_text(renderer, status)?;
            }
            self.leave_running(
                renderer,
                match ended.outcome {
                    TurnOutcome::WaitingForInput => "waiting for answer",
                    TurnOutcome::Cancelled => "cancelled",
                    _ => "interrupted",
                },
            )?;
        }
        self.transcript.apply(record);
        match &record.payload {
            Payload::Dialogue(DialoguePayload::SteeringAdmitted(message)) => match status {
                Some(status) => super::pending_input::show_delivery(status, &message.text),
                None => renderer.render(TerminalEvent::Result(&format!("You › {}", message.text))),
            },
            // The text of a request that is sent again was never accepted.
            Payload::Model(ModelPayload::StepStarted(_)) if writing => {
                finish_text(renderer, status)
            }
            Payload::Model(ModelPayload::TextDelta(delta)) => {
                write_text(renderer, status, &delta.text)
            }
            Payload::Model(ModelPayload::StepCompleted(step)) => {
                if !writing
                    && let Some(text) = step.text.as_deref().filter(|t| !t.trim().is_empty())
                {
                    write_text(renderer, status, text)?;
                }
                finish_text(renderer, status)?;
                let Some(status) = status else {
                    return Ok(());
                };
                let thought = self.changed_by(record).find_map(|entry| match &entry.item {
                    TranscriptItem::Reasoning { text, .. } => Some(text.chars().count()),
                    _ => None,
                });
                if let Some(chars) = thought {
                    renderer.render(TerminalEvent::Result(&format!("Thinking · {chars} chars")))?;
                }
                status.activity(TerminalState::Working, None)
            }
            Payload::Tools(ToolsPayload::Call(call)) => match status {
                Some(status) => self.show_tools(status),
                None => renderer.render(TerminalEvent::Result(&format!("{} …", call.name))),
            },
            Payload::Tools(ToolsPayload::Result(_)) => {
                if let Some(status) = status {
                    self.show_tools(status)?;
                }
                match self.changed_by(record).find_map(tool) {
                    Some(tool) => show_result(renderer, status, tool),
                    None => Ok(()),
                }
            }
            _ => Ok(()),
        }
    }

    /// The entries whose latest change is `record`.
    fn changed_by(&self, record: &Record) -> impl Iterator<Item = &TranscriptEntry> {
        let seq = record.session.seq;
        self.transcript
            .entries()
            .iter()
            .rev()
            .map(|entry| &**entry)
            .filter(move |entry| entry.last == seq)
    }

    fn running(&self) -> impl Iterator<Item = &ToolEntry> {
        self.transcript
            .entries()
            .iter()
            .filter_map(|entry| tool(entry))
            .filter(|tool| tool.status == ToolStatus::Running)
    }

    /// Says what became of the calls the terminal stops showing as running.
    pub(super) fn leave_running(
        &self,
        renderer: &mut TerminalRenderer<impl Write>,
        state: &str,
    ) -> io::Result<()> {
        for tool in self.running() {
            // The question itself is asked next.
            if tool.name == "question" && state == "waiting for answer" {
                continue;
            }
            renderer.render(TerminalEvent::Result(&format!(
                "• {} · {state}",
                label(tool)
            )))?;
        }
        Ok(())
    }

    pub(super) fn show_tools(&self, status: &TerminalStatus) -> io::Result<()> {
        let mut running = self.running();
        let Some(first) = running.next() else {
            return status.activity(TerminalState::Working, None);
        };
        let first = preview(&label(first));
        match running.count() {
            0 => status.activity(TerminalState::RunningTool, Some(format!("  • {first}"))),
            rest => status.activity(
                TerminalState::RunningTools,
                Some(format!("  • {} tools · {first}", rest + 1)),
            ),
        }
    }
}

fn tool(entry: &TranscriptEntry) -> Option<&ToolEntry> {
    match &entry.item {
        TranscriptItem::Tool(tool) => Some(tool),
        _ => None,
    }
}

fn write_text(
    renderer: &mut TerminalRenderer<impl Write>,
    status: Option<&TerminalStatus>,
    text: &str,
) -> io::Result<()> {
    let Some(status) = status else {
        return renderer.render(TerminalEvent::TextDelta(text));
    };
    status.activity(TerminalState::Responding, None)?;
    status.markdown_delta(text)
}

fn finish_text(
    renderer: &mut TerminalRenderer<impl Write>,
    status: Option<&TerminalStatus>,
) -> io::Result<()> {
    match status {
        Some(status) => status.finish_markdown(),
        None => renderer.finish(),
    }
}

fn show_result(
    renderer: &mut TerminalRenderer<impl Write>,
    status: Option<&TerminalStatus>,
    tool: &ToolEntry,
) -> io::Result<()> {
    let (ok, detail) = outcome(tool);
    let Some(status) = status else {
        let detail = detail
            .as_deref()
            .unwrap_or(if ok { "done" } else { "failed" });
        let line = format!("{}: {detail}", tool.name);
        return renderer.render(if ok {
            TerminalEvent::Result(&line)
        } else {
            TerminalEvent::Error(&line)
        });
    };
    if !ok {
        return status.tool_result(&label(tool), detail.as_deref().unwrap_or(""), Some(false));
    }
    let waiting = matches!(
        tool.name.as_str(),
        "tool_list" | "process_wait" | "agent_wait" | "process_status" | "agent_status"
    );
    // The task monitor owns the row and the eventual result of a process.
    let background = matches!(
        tool.summary(),
        Some(ToolSummary::Process { id: Some(_), .. })
    );
    if waiting || background && matches!(tool.name.as_str(), "shell" | "exec") {
        return Ok(());
    }
    match (tool.summary(), detail) {
        // The outcome names the file: the call's label would repeat it.
        (Some(ToolSummary::File { .. }), Some(detail))
            if matches!(tool.name.as_str(), "write" | "edit" | "mkdir" | "delete") =>
        {
            status.tool_result(&detail, "", Some(true))
        }
        (_, detail) => status.tool_result(
            &tool_label(&tool.name, &tool.arguments, true),
            detail.as_deref().unwrap_or(""),
            Some(true),
        ),
    }
}

/// Whether the call did what it was asked to, and a few words about it.
fn outcome(tool: &ToolEntry) -> (bool, Option<String>) {
    let detail = match tool.summary() {
        None => return (tool.status == ToolStatus::Done, None),
        Some(ToolSummary::Error { message }) => return (false, Some(preview(message))),
        Some(ToolSummary::ProcessFailed { status, exit_code }) => {
            let detail = match (status.as_str(), exit_code) {
                ("exited", Some(code)) => format!("Exit {code}"),
                ("exited", None) => "terminated without an exit code".into(),
                ("timed_out", _) => "timed out".into(),
                (status, _) => status.into(),
            };
            return (false, Some(detail));
        }
        Some(ToolSummary::File { status, path }) => format!("{} {}", title(status), preview(path)),
        Some(ToolSummary::Changes { files, lines }) => change_detail(&tool.name, *files, *lines),
        Some(ToolSummary::Process { id: Some(id), .. }) => format!("#{id} · Started"),
        Some(ToolSummary::Process { elapsed_ms, .. }) => {
            format!("{:.1}s", *elapsed_ms as f64 / 1000.0)
        }
        Some(count @ ToolSummary::Count { .. }) => count.to_string(),
    };
    (true, Some(detail))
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

fn title(text: &str) -> String {
    let mut chars = text.chars();
    chars.next().map_or_else(String::new, |ch| {
        format!("{}{}", ch.to_uppercase(), chars.as_str())
    })
}

/// The call in a few words: what it does and to what.
pub(super) fn label(tool: &ToolEntry) -> String {
    tool_label(&tool.name, &tool.arguments, false)
}

/// `done` says that the call has done what it was asked to.
fn tool_label(name: &str, arguments: &Value, done: bool) -> String {
    let Some(fields) = arguments.as_object() else {
        return format!("{name} · arguments unavailable");
    };
    let get = |key: &str| {
        fields
            .get(key)
            .and_then(Value::as_str)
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
    let verb = |doing, did| if done { did } else { doing };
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
            if let Some(paths) = fields.get("paths").and_then(Value::as_array) {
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
            if fields.get("pattern").is_some_and(Value::is_array) {
                list("pattern")
            } else {
                query("pattern")
            },
            get("path")
                .or_else(|| get("directory"))
                .unwrap_or_else(|| ".".into())
        ),
        "glob" => target("Find", get("pattern").unwrap_or_default()),
        "write" => target(verb("Write", "Created"), path()),
        "edit" => target(verb("Edit", "Edited"), path()),
        "apply_patch" => verb("Apply patch", "Applied patch").into(),
        "mkdir" => target(verb("Create directory", "Created directory"), path()),
        "delete" => target(verb("Delete", "Deleted"), path()),
        "move" => format!(
            "{} {} → {}",
            verb("Move", "Moved"),
            path(),
            get("destination").unwrap_or_default()
        ),
        "shell" => list("script"),
        "exec" => {
            let program = get("program").unwrap_or_default();
            let program = program.rsplit(['/', '\\']).next().unwrap_or(&program);
            let args = fields.get("args").and_then(Value::as_array);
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
                verb("Rename", "Renamed")
            },
            path(),
            list("new_name")
        ),
        "semantic_search" => target("Search", query("query")),
        "git_status" => "Git status".into(),
        "git_diff" => format!(
            "Git diff · {}",
            if fields.get("staged").and_then(Value::as_bool) == Some(true) {
                "staged"
            } else {
                "unstaged"
            }
        ),
        "git_log" => "Git log".into(),
        "git_show" => target("Git commit", list("commit")),
        "git_worktrees" => "Git worktrees".into(),
        "file_history" => target("History ·", path()),
        "file_undo" => target(verb("Undo changes in", "Undid changes in"), path()),
        "file_redo" => target(verb("Reapply changes in", "Reapplied changes in"), path()),
        "file_restore" => target(verb("Restore", "Restored"), path()),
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
        "skill_read" => target(verb("Load skill", "Loaded skill"), id()),
        "artifact_write" => target(verb("Save artifact", "Saved artifact"), id()),
        "artifact_read" => target("Read artifact", id()),
        "artifact_list" => "Artifacts".into(),
        "web_search" => target("Web search", query("query")),
        "web_fetch" => target(verb("Open", "Opened"), list("url")),
        "github_search_repos" => target("GitHub search", query("query")),
        "web_download" => target(verb("Download", "Downloaded"), list("url")),
        "memory_search" => target("Memory search", query("query")),
        "memory_add" => target(verb("Save memory", "Saved memory"), id()),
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
        "mcp_get_prompt" => format!(
            "{} MCP prompt · {} · {}",
            verb("Load", "Loaded"),
            list("server"),
            list("name")
        ),
        "mcp_call" => format!("{} › {}", list("server"), list("tool")),
        _ => generic_label(name, fields),
    }
}

fn generic_label(name: &str, fields: &serde_json::Map<String, Value>) -> String {
    let mut fields = fields.into_iter().collect::<Vec<_>>();
    fields.sort_by_key(|(key, _)| !matches!(key.as_str(), "path" | "script" | "program"));
    let omitted = fields.len().saturating_sub(3);
    let mut parts = Vec::new();
    for (key, value) in fields.into_iter().take(3) {
        let text = argument_value(value);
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

fn argument_value(value: &Value) -> String {
    match value {
        Value::String(text) => {
            let mut lines = text.lines();
            let first = lines.next().unwrap_or_default();
            let mut display = shorten(first, 56);
            let extra = lines.count();
            if extra > 0 {
                display.push_str(&format!(" (+{extra} lines)"));
            }
            display
        }
        Value::Array(items) => {
            let mut shown = items
                .iter()
                .take(2)
                .map(|item| match item {
                    Value::String(text) => shorten(text.lines().next().unwrap_or_default(), 34),
                    Value::Array(items) => format!("[{} items]", items.len()),
                    Value::Object(fields) => format!("{{{} fields}}", fields.len()),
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
        Value::Object(fields) => format!("{{{} fields}}", fields.len()),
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
    use serde_json::json;

    #[test]
    fn a_finished_call_says_what_it_did_whatever_its_target_is_called() {
        let label = |done| {
            tool_label(
                "move",
                &json!({"path":"Move.md","destination":"docs/Move.md"}),
                done,
            )
        };
        assert_eq!(label(false), "Move Move.md → docs/Move.md");
        assert_eq!(label(true), "Moved Move.md → docs/Move.md");
    }

    #[test]
    fn goal_checks_have_a_distinct_label() {
        assert_eq!(
            tool_label("session_goal", &json!({"action":"get"}), false),
            "Read session goal"
        );
        assert_eq!(
            tool_label("session_goal", &json!({"action":"checks","id":1}), false),
            "List goal checks"
        );
    }

    #[test]
    fn tool_labels_show_paths_and_commands_without_json_wrappers() {
        assert_eq!(
            tool_label(
                "edit",
                &json!({"path":"src/lib.rs","snapshot_id":"abc","changes":[{"old":"x","new":"y"}]}),
                false,
            ),
            "Edit src/lib.rs"
        );
        assert_eq!(
            tool_label("read", &json!({"path":"docs/terminal.md"}), false),
            "Read docs/terminal.md"
        );
        assert_eq!(
            tool_label(
                "exec",
                &json!({"args":["test","--locked"],"program":"cargo"}),
                false,
            ),
            "cargo test --locked"
        );
        assert_eq!(
            tool_label("tool_list", &json!({}), false),
            "Available tools"
        );
        assert_eq!(
            tool_label(
                "read_batch",
                &json!({"paths":["a.rs","b.rs","c.rs","d.rs"]}),
                false,
            ),
            "Read 4 files · a.rs, b.rs, +2 more"
        );
        assert_eq!(
            tool_label(
                "shell",
                &json!({"script":"cargo test\nnext command"}),
                false
            ),
            "cargo test (+1 lines)"
        );
    }
}
