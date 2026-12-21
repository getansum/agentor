//! Model-only rendering. The journal and client events use the original result.
use std::{borrow::Cow, fmt::Write as _};

use agentor_model::{Message, ToolCall};
use serde_json::{Map, Value, json};

pub(in crate::session::context) fn project<'a>(
    messages: &[Message],
    mut view: Cow<'a, [Message]>,
) -> Cow<'a, [Message]> {
    let mut calls = &[][..];
    for (index, message) in messages.iter().enumerate() {
        match message {
            Message::Assistant(assistant) => calls = &assistant.tool_calls,
            Message::Tool(result) if result.images.is_empty() => {
                let Some(call) = calls.iter().find(|call| call.id == result.tool_call_id) else {
                    continue;
                };
                let Message::Tool(projected) = &view[index] else {
                    continue;
                };
                if let Some(text) = render(call, &projected.content)
                    && let Message::Tool(projected) = &mut view.to_mut()[index]
                {
                    projected.content = text;
                }
            }
            _ => {}
        }
    }
    super::freshness::annotate(messages, &mut view);
    view
}

/// Separate page envelopes from their payloads. Metadata (including fields
/// added by newer tool versions) stays verbatim; only named payloads can shrink.
#[derive(Clone, Copy)]
enum Page {
    Read,
    Batch {
        key: &'static str,
        child: &'static str,
    },
    Array(&'static str),
    Text(&'static [&'static str]),
    Log,
    Lsp,
    Board,
    Command,
    ArchivedMcp,
}

fn page(name: &str) -> Option<Page> {
    Some(match name {
        "read" => Page::Read,
        "read_batch" => Page::Batch {
            key: "results",
            child: "read",
        },
        "project_map" => Page::Batch {
            key: "files",
            child: "symbols",
        },
        "grep" | "web_fetch" => Page::Array("lines"),
        "glob" => Page::Array("paths"),
        "symbols" => Page::Array("symbols"),
        "artifact_list" => Page::Array("artifacts"),
        "agent_diff" => Page::Text(&["base", "current", "proposed"]),
        "git_status" | "git_diff" | "git_log" | "git_show" | "git_worktrees" | "mcp_result"
        | "skill_read" | "artifact_read" => Page::Text(&["text"]),
        "definitions" | "references" | "diagnostics" | "rename_symbol" => Page::Lsp,
        "process_log" | "agent_reply" | "diagnostic_output" => Page::Log,
        "team_board" => Page::Board,
        "shell" | "exec" | "process_wait" | "process_output" => Page::Command,
        _ => return None,
    })
}

fn output_page(name: &str, fields: &Map<String, Value>) -> Option<Page> {
    // Only the locally constructed archive envelope is retrievable. Never
    // suggest a repeated remote invocation or shorten an arbitrary MCP result.
    if matches!(
        name,
        "mcp_call" | "mcp_read_resource" | "mcp_get_prompt" | "tool_search"
    ) && fields.get("mcp_result").is_some_and(Value::is_string)
        && fields.get("bytes").is_some_and(Value::is_u64)
        && fields.get("read").is_some_and(Value::is_string)
    {
        return Some(Page::ArchivedMcp);
    }
    page(name)
}

fn render(call: &ToolCall, content: &str) -> Option<String> {
    // Keep small batch envelopes machine-readable; render the source-heavy
    // batches where projecting the per-file rows is worthwhile.
    // A live board is a review/coordination contract, not just prose. Keep
    // the current page structured; older copies can be reduced under pressure.
    if call.name == "team_board" || (call.name == "read_batch" && content.len() <= 512) {
        return None;
    }
    if page(&call.name).is_none()
        && !matches!(
            call.name.as_str(),
            "mcp_call" | "mcp_read_resource" | "mcp_get_prompt" | "tool_search"
        )
    {
        return None;
    }
    let mut value: Value = serde_json::from_str(content).ok()?;
    // Workspace feature unification can enable serde_json's preserve_order.
    // Keep line metadata and annotations stable in either build.
    if matches!(call.name.as_str(), "read" | "read_batch" | "grep") {
        value.sort_all_objects();
    }
    let fields = value.as_object()?;
    if fields.contains_key("error") || fields.contains_key("output_omitted") {
        return None;
    }
    let text = match output_page(&call.name, fields)? {
        Page::Command => command(fields)?,
        Page::Read if fields.contains_key("lines") => lines(call, fields, None)?,
        Page::Array("lines") if call.name == "grep" => lines(call, fields, None)?,
        shape => render_page(&call.name, shape, fields, Some(call))?,
    };
    (text.len() < content.len()).then_some(text)
}

fn log_name(name: &str, fields: &Map<String, Value>) -> &'static str {
    if name == "agent_reply" || fields.get("stream").and_then(Value::as_str) == Some("reply") {
        "agent_reply"
    } else {
        "process_log"
    }
}

fn render_page(
    name: &str,
    shape: Page,
    fields: &Map<String, Value>,
    call: Option<&ToolCall>,
) -> Option<String> {
    let mut out = String::new();
    let name = if matches!(shape, Page::Log) {
        log_name(name, fields)
    } else {
        name
    };
    writeln!(out, "{name}").ok()?;
    if name == "mcp_result"
        && !fields.contains_key("id")
        && let Some(id) = call.and_then(|call| call.arguments.get("id"))
    {
        writeln!(out, "id: {id}").ok()?;
    }
    for (key, value) in fields {
        match shape {
            Page::Batch {
                key: payload,
                child,
            } if key == payload => {
                for row in value.as_array()? {
                    let row = row.as_object()?;
                    let path = row.get("path")?;
                    writeln!(out, "{key} entry:").ok()?;
                    for (field, value) in row {
                        if field == "result"
                            && let Some(fields) = value.as_object()
                            && let Some(rendered) =
                                if child == "read" && fields.contains_key("lines") {
                                    lines(call?, fields, Some(path))
                                } else {
                                    render_page(child, page(child)?, fields, None)
                                }
                        {
                            out.push_str(&rendered);
                        } else {
                            writeln!(out, "{field}: {value}").ok()?;
                        }
                    }
                }
            }
            Page::Read if key == "text" && value.is_string() => text_field(&mut out, key, value)?,
            Page::Text(keys) if keys.contains(&key.as_str()) && value.is_string() => {
                text_field(&mut out, key, value)?;
            }
            Page::Log if key == "text" => text_field(&mut out, key, value)?,
            Page::ArchivedMcp if key == "preview" => text_field(&mut out, key, value)?,
            Page::Array(payload) if key == payload => rows(&mut out, key, value)?,
            Page::Log if key == "matches" => rows(&mut out, key, value)?,
            Page::Board if key == "items" => rows(&mut out, key, value)?,
            Page::Lsp if key == "result" && value.is_array() => rows(&mut out, key, value)?,
            _ => writeln!(out, "{key}: {value}").ok()?,
        }
    }
    Some(out)
}

fn archive_attempt(fields: &Map<String, Value>, stream: &str) -> Option<u64> {
    for key in ["process_log", "diagnostics"] {
        if let Some(meta) = fields.get(key)
            && meta[stream]["bytes"].as_u64().is_some()
            && let Some(id) = meta["attempt_id"].as_u64()
        {
            return Some(id);
        }
    }
    None
}

/// Under context pressure remove only a recognized payload. The original tool
/// call is still present, as are all result cursors and status fields. A
/// continuation stays a continuation; it never points into the omitted page.
pub(super) fn shorten(call: &ToolCall, original: &str, shown: &str) -> Option<String> {
    let name = call.name.as_str();
    let (mut fields, legacy_text) = match serde_json::from_str::<Value>(original) {
        Ok(Value::Object(fields)) => (fields, false),
        // Older read observations may be plain text. This is safe only for the
        // known repeatable readers with a legacy plaintext contract.
        Err(_) if matches!(name, "read" | "read_batch" | "grep") => (Map::new(), true),
        _ => return None,
    };
    if fields.contains_key("error") || fields.contains_key("output_omitted") {
        return None;
    }
    let shape = output_page(name, &fields)?;
    if name == "diagnostic_output"
        && let Some(stream) = call.arguments.get("stream")
    {
        fields.entry("stream").or_insert_with(|| stream.clone());
    }
    let note = match shape {
        Page::Command
            if ["stdout", "stderr"]
                .into_iter()
                .any(|key| archive_attempt(&fields, key).is_some()) =>
        {
            "Read the saved streams with process_log; do not rerun the command."
        }
        Page::Command => {
            "Earlier legacy command output shortened; no saved stream is referenced. Do not rerun the command."
        }
        Page::ArchivedMcp => {
            "Retrieve the omitted bytes with mcp_result; do not repeat the originating MCP call."
        }
        Page::Text(_) if name == "mcp_result" => {
            "Retrieve the omitted bytes with mcp_result; do not repeat the originating MCP call."
        }
        Page::Log if log_name(name, &fields) == "agent_reply" => {
            "Retrieve the omitted page with agent_reply; do not restart the worker."
        }
        Page::Log => "Retrieve the omitted page with process_log; do not rerun the command.",
        Page::Board => {
            "Earlier board details shortened. Read team_board for current details before acting."
        }
        Page::Text(_) if name == "skill_read" => {
            "Read the skill again with the original arguments before relying on omitted instructions."
        }
        Page::Lsp => {
            "Repeat this language-server query if needed; source and diagnostics may have changed."
        }
        _ => {
            "Earlier output omitted under context pressure. Use the remaining context and inspect only a specific missing detail if needed; repeated unchanged reads may pause the turn."
        }
    };
    let mut omitted = Map::new();
    if !legacy_text {
        shorten_payload(shape, &mut fields, &mut omitted);
        if omitted.is_empty() {
            return None;
        }
    }
    if name == "mcp_result"
        && let Some(id) = call.arguments.get("id")
    {
        fields.entry("id").or_insert_with(|| id.clone());
    }
    if shown.starts_with(super::freshness::STALE)
        && let Some((notice, _)) = shown.split_once('\n')
    {
        fields.insert("freshness".into(), json!(notice));
    }
    fields.insert("output_omitted".into(), json!(true));
    fields.insert("original_bytes".into(), json!(original.len()));
    fields.insert("projection_note".into(), json!(note));
    if !omitted.is_empty() {
        fields.insert("omitted_payload".into(), json!(omitted));
    }
    Some(Value::Object(fields).to_string())
}

fn shorten_payload(shape: Page, fields: &mut Map<String, Value>, omitted: &mut Map<String, Value>) {
    match shape {
        Page::Read => {
            omit_array(fields, "lines", omitted);
            omit_text(fields, "text", omitted);
        }
        Page::Batch { key, child } => {
            let Some(rows) = fields.get_mut(key).and_then(Value::as_array_mut) else {
                return;
            };
            for row in rows {
                if let Some(result) = row.get_mut("result").and_then(Value::as_object_mut)
                    && !result.contains_key("error")
                {
                    let mut details = Map::new();
                    if let Some(shape) = page(child) {
                        shorten_payload(shape, result, &mut details);
                    }
                    if !details.is_empty() {
                        result.insert("omitted_payload".into(), json!(details));
                        omitted.insert(key.into(), json!("see per-entry omissions"));
                    }
                }
            }
        }
        Page::Text(keys) => {
            for &key in keys {
                omit_text(fields, key, omitted);
            }
        }
        Page::Array(key) => omit_array(fields, key, omitted),
        Page::Log => {
            omit_text(fields, "text", omitted);
            // Match byte ranges are useful references even without snippets.
            omit_row_text(fields, "matches", "snippet", omitted);
        }
        Page::Lsp => {
            // Keep rename targets, edit ranges and operation kinds. Replacing
            // only `newText` avoids eliding destinations of checked edits.
            if let Some(result) = fields.get_mut("result").and_then(Value::as_object_mut) {
                let mut shortened = false;
                if let Some(changes) = result.get_mut("changes").and_then(Value::as_object_mut) {
                    for edits in changes.values_mut() {
                        shortened |= shorten_edit_texts(edits);
                    }
                }
                if let Some(changes) = result
                    .get_mut("documentChanges")
                    .and_then(Value::as_array_mut)
                {
                    for change in changes {
                        if let Some(edits) = change.get_mut("edits") {
                            shortened |= shorten_edit_texts(edits);
                        }
                    }
                }
                if shortened {
                    omitted.insert("result".into(), json!({"shortened_field": "newText"}));
                }
            } else {
                omit_array(fields, "result", omitted);
            }
        }
        Page::Board => omit_row_text(fields, "items", "expected_result", omitted),
        Page::Command => {
            let legacy_exited = fields.get("exit_code").is_some()
                && fields.get("success").is_some()
                && !fields.contains_key("notice");
            for key in ["stdout", "stderr"] {
                if let Some(attempt) = archive_attempt(fields, key) {
                    if let Some(stream) = fields.get_mut(key).and_then(Value::as_object_mut) {
                        let mut details = Map::new();
                        omit_text(stream, "text", &mut details);
                        omit_text(stream, "tail", &mut details);
                        if !details.is_empty() {
                            omitted.insert(
                                key.into(),
                                json!({"attempt_id":attempt,"details":details}),
                            );
                        }
                    }
                } else if legacy_exited {
                    // Historical command results used plain strings for their
                    // streams. Keep an explicit preview, never a replay hint.
                    if let Some(bytes) = preview_text(fields, key) {
                        omitted.insert(key.into(), json!({"original_bytes": bytes}));
                    }
                }
            }
        }
        Page::ArchivedMcp => omit_text(fields, "preview", omitted),
    }
}

fn shorten_edit_texts(edits: &mut Value) -> bool {
    let mut shortened = false;
    if let Some(edits) = edits.as_array_mut() {
        for edit in edits {
            if let Some(edit) = edit.as_object_mut()
                && edit
                    .get("newText")
                    .and_then(Value::as_str)
                    .is_some_and(|text| text.len() > 128)
            {
                edit.remove("newText");
                edit.insert("newText_omitted".into(), json!(true));
                shortened = true;
            }
        }
    }
    shortened
}

fn omit_array(fields: &mut Map<String, Value>, key: &str, omitted: &mut Map<String, Value>) {
    if let Some(count) = fields.get(key).and_then(Value::as_array).map(Vec::len)
        && count != 0
    {
        fields.remove(key);
        omitted.insert(key.into(), json!({"entries": count}));
    }
}

fn omit_text(fields: &mut Map<String, Value>, key: &str, omitted: &mut Map<String, Value>) {
    if let Some(text) = fields.get(key).and_then(Value::as_str)
        && !text.is_empty()
    {
        omitted.insert(key.into(), json!({"bytes": text.len()}));
        fields.remove(key);
    }
}

fn preview_text(fields: &mut Map<String, Value>, key: &str) -> Option<usize> {
    let text = fields.get(key)?.as_str()?;
    let len = text.len();
    if len <= 128 {
        return None;
    }
    let end = text.floor_char_boundary(96);
    let preview = format!("{}… [omitted]", &text[..end]);
    fields.insert(key.into(), json!(preview));
    Some(len)
}

fn omit_row_text(
    fields: &mut Map<String, Value>,
    key: &str,
    text_key: &str,
    omitted: &mut Map<String, Value>,
) {
    if let Some(rows) = fields.get_mut(key).and_then(Value::as_array_mut) {
        for row in rows {
            if let Some(row) = row.as_object_mut()
                && preview_text(row, text_key).is_some()
            {
                omitted.insert(key.into(), json!({"shortened_field": text_key}));
            }
        }
    }
}

fn rows(out: &mut String, key: &str, value: &Value) -> Option<()> {
    let rows = value.as_array()?;
    writeln!(out, "{key} ({}):", rows.len()).ok()?;
    let columns: &[&str] = match key {
        "symbols" => &[
            "name",
            "kind",
            "line",
            "byte_column",
            "start_line",
            "end_line",
        ],
        "lines" => &["line", "text"],
        "matches" => &[
            "start_byte",
            "end_byte",
            "snippet_start_byte",
            "snippet_end_byte",
            "snippet",
        ],
        "items" => &["id", "status", "assignee", "requirement", "stale"],
        "result" => &["uri", "range"],
        _ => &[],
    };
    if !columns.is_empty() && !rows.is_empty() {
        writeln!(out, "columns: {}", columns.join(" | ")).ok()?;
    }
    for row in rows {
        if !columns.is_empty()
            && let Some(fields) = row.as_object()
            && columns.iter().all(|key| fields.contains_key(*key))
        {
            for (index, key) in columns.iter().enumerate() {
                if index != 0 {
                    out.push_str(" | ");
                }
                write!(out, "{}", fields[*key]).ok()?;
            }
            for (key, value) in fields {
                if !columns.contains(&key.as_str()) {
                    write!(out, " | {key}: {value}").ok()?;
                }
            }
            out.push('\n');
        } else {
            writeln!(out, "{row}").ok()?;
        }
    }
    Some(())
}

fn text_field(out: &mut String, key: &str, value: &Value) -> Option<()> {
    let text = value.as_str()?;
    // Leave nonprinting characters in JSON escapes. Byte count keeps the
    // boundary and final newline unambiguous even if the text looks like metadata.
    if text
        .chars()
        .any(|ch| ch.is_control() && !matches!(ch, '\n' | '\t'))
    {
        writeln!(out, "{key}: {value}").ok()?;
    } else {
        writeln!(out, "{key} ({} UTF-8 bytes):", text.len()).ok()?;
        out.push_str(text);
        out.push('\n');
    }
    Some(())
}

fn lines(
    call: &ToolCall,
    fields: &Map<String, Value>,
    batch_path: Option<&Value>,
) -> Option<String> {
    let grep = call.name == "grep";
    let mut out = String::new();
    if grep {
        out.push_str("grep\n");
    } else {
        let path = fields
            .get("path")
            .or(batch_path)
            .or_else(|| call.arguments.get("path"))?;
        path.as_str()?;
        writeln!(out, "read {path}").ok()?;
    }
    for (key, value) in fields {
        if key == "lines"
            || (!grep && key == "path")
            || value.is_null() && key == "next_line"
            || (key == "truncated" && value == &Value::Bool(false))
        {
            continue;
        }
        writeln!(out, "{key}: {value}").ok()?;
    }
    let mut last_path = None;
    for row in fields.get("lines")?.as_array()? {
        let row = row.as_object()?;
        if grep {
            let path = row.get("path")?;
            path.as_str()?;
            if last_path != Some(path) {
                writeln!(out, "file {path}").ok()?;
                last_path = Some(path);
            }
        }
        match (row.get("number"), row.get("label")) {
            (Some(number), None) => write!(out, "{}", number.as_u64()?).ok()?,
            (None, Some(label)) if !grep => out.push_str(label.as_str()?),
            _ => return None,
        }
        for (key, value) in row {
            match key.as_str() {
                "number" | "label" | "text" => {}
                "path" if grep => {}
                "matched" if grep => match value.as_bool()? {
                    true => out.push_str(" [match]"),
                    false => out.push_str(" [context]"),
                },
                "truncated" if value.as_bool()? => out.push_str(" [truncated]"),
                "truncated" => {}
                "byte_offset" => write!(out, " [byte_offset={}]", value.as_u64()?).ok()?,
                "ending" if !grep => out.push_str(match value.as_str()? {
                    "\r\n" => " [CRLF]",
                    "\n" => " [LF]",
                    "" => " [no EOL]",
                    _ => return None,
                }),
                _ => return None,
            }
        }
        out.push_str(" | ");
        let text = row.get("text")?.as_str()?;
        // Multiline hashlines include their ending. Keep control characters
        // unambiguous without adding quotes to ordinary source lines.
        if text.chars().any(|ch| ch.is_control() && ch != '\t') {
            writeln!(out, "[escaped] {}", row["text"]).ok()?;
        } else {
            writeln!(out, "{text}").ok()?;
        }
    }
    Some(out)
}

fn command(fields: &Map<String, Value>) -> Option<String> {
    // Recognize captured streams only. Queued, waiting, PTY and other shapes
    // retain their existing hints/structure.
    let streams = ["stdout", "stderr"].map(|key| (key, fields.get(key).and_then(Value::as_object)));
    let mut out = String::new();
    for (key, value) in fields {
        if key != "stdout" && key != "stderr" {
            writeln!(out, "{key}: {value}").ok()?;
        }
    }
    // One budget for both streams. Give stderr more room when the command fails,
    // but let either stream use unused space from the other.
    const BUDGET: usize = 4096;
    let [stdout_len, stderr_len] = streams.map(|(_, stream)| {
        stream
            .and_then(|s| s.get("text"))
            .and_then(Value::as_str)
            .map_or(0, str::len)
    });
    let stderr_share = if fields.get("success") == Some(&Value::Bool(false)) {
        2560
    } else {
        2048
    };
    let stdout_share = BUDGET - stderr_share;
    let budgets = [
        BUDGET - stderr_len.min(stderr_share.max(BUDGET.saturating_sub(stdout_len))),
        BUDGET - stdout_len.min(stdout_share.max(BUDGET.saturating_sub(stderr_len))),
    ];
    for ((key, stream), budget) in streams.into_iter().zip(budgets) {
        let stream = stream?;
        let text = stream.get("text")?.as_str()?;
        let truncated = stream.get("truncated")?.as_bool()?;
        let reached_eof = stream.get("reached_eof")?.as_bool()?;
        let tail = stream
            .get("tail")
            .and_then(Value::as_str)
            .filter(|tail| !tail.is_empty());
        out.push_str(key);
        if truncated {
            out.push_str(" [truncated]");
        }
        if !reached_eof {
            out.push_str(" [EOF not reached]");
        }
        for (field, value) in stream {
            if !matches!(
                field.as_str(),
                "text" | "tail" | "truncated" | "reached_eof"
            ) {
                write!(out, " [{field}={value}]").ok()?;
            }
        }
        if text.is_empty() && tail.is_none() {
            out.push_str(": (empty)\n");
            continue;
        }
        out.push_str(":\n");
        let archived = archive_attempt(fields, key);
        if archived.is_none() || (text.len() <= budget && tail.is_none()) {
            if archived.is_none() && tail.is_some() {
                // An unarchived tail cannot be recovered from a process log.
                return None;
            }
            stream_block(&mut out, text);
        } else {
            let tail_source = tail.or((!truncated).then_some(text));
            let tail_budget = tail_source.map_or(0, |end| end.len().min(budget / 2));
            let head = &text[..text.floor_char_boundary((budget - tail_budget).min(text.len()))];
            stream_block(&mut out, head);
            let id = archived?;
            writeln!(out, "[output omitted; inspect saved output with process_log(attempt_id={id}, stream={key:?})]").ok()?;
            if let Some(end) = tail_source.filter(|_| tail_budget != 0) {
                stream_block(
                    &mut out,
                    &end[end.ceil_char_boundary(end.len() - tail_budget)..],
                );
            }
        }
    }
    Some(out)
}

fn stream_block(out: &mut String, text: &str) {
    // Keep ordinary logs readable, but never emit raw terminal control codes.
    for ch in text.chars() {
        if ch.is_control() && !matches!(ch, '\t' | '\r' | '\n') {
            out.extend(ch.escape_default());
        } else {
            out.push(ch);
        }
    }
    if !text.ends_with('\n') {
        out.push('\n');
    }
}
