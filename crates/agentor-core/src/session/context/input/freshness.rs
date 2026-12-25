//! Request-only freshness inferred from confirmed workspace tool results.
use std::{
    borrow::Cow,
    collections::{BTreeSet, HashSet},
};

use agentor_model::{Message, ToolCall};
use serde_json::Value;

use super::super::pins;

const OUTDATED_PATHS_LIMIT: usize = 16;

pub(super) const STALE: &str = "Historical read (file changed later): ";

pub(super) fn path_key(path: &str) -> &str {
    let path = path.trim_start_matches("./");
    if path.is_empty() { "." } else { path }
}

pub(super) fn changed_paths(call: &ToolCall, content: &str) -> Vec<String> {
    if !matches!(
        call.name.as_str(),
        "edit" | "write" | "delete" | "move" | "apply_patch"
    ) {
        return Vec::new();
    }
    let Ok(value) = serde_json::from_str::<Value>(content) else {
        return Vec::new();
    };
    let status = value["status"].as_str().unwrap_or_default();
    if call.name == "apply_patch" {
        if !matches!(status, "applied" | "publication_failed") {
            return Vec::new();
        }
        return value["written"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(|p| path_key(p).to_owned())
            .collect();
    }
    let published = status == "published"
        && value["retry_safe"] == false
        && value.get("history_error").is_some();
    if !published
        && !matches!(
            (call.name.as_str(), status),
            ("edit", "edited")
                | ("write", "created" | "edited")
                | ("delete", "deleted")
                | ("move", "moved")
        )
    {
        return Vec::new();
    }
    let path = |field| {
        value
            .get(field)
            .or_else(|| call.arguments.get(field))
            .and_then(Value::as_str)
    };
    let mut paths = Vec::new();
    if let Some(p) = path("path") {
        paths.push(path_key(p).to_owned());
    }
    if call.name == "move"
        && let Some(p) = path("destination")
    {
        paths.push(path_key(p).to_owned());
    }
    paths
}

pub(super) fn annotate(messages: &[Message], view: &mut Cow<'_, [Message]>) {
    let mut calls = &[][..];
    let mut results = Vec::new();
    for (index, message) in messages.iter().enumerate() {
        match message {
            Message::Assistant(a) => calls = &a.tool_calls,
            Message::Tool(result) => {
                if let Some(call) = calls.iter().find(|c| c.id == result.tool_call_id) {
                    results.push((index, call, result));
                }
            }
            _ => {}
        }
    }
    let mut changed = HashSet::new();
    for (index, call, result) in results.into_iter().rev() {
        changed.extend(changed_paths(call, &result.content));
        if changed.is_empty() || !matches!(call.name.as_str(), "read" | "read_batch") {
            continue;
        }
        let Ok(value) = serde_json::from_str::<Value>(&result.content) else {
            continue;
        };
        let mut stale = BTreeSet::new();
        let mut note = |path: &str, page: &Value| {
            if changed.contains(path_key(path)) && has_content(page) {
                stale.insert(path.to_owned());
            }
        };
        if call.name == "read" {
            if let Some(path) = value["path"]
                .as_str()
                .or_else(|| call.arguments.get("path").and_then(Value::as_str))
            {
                note(path, &value);
            }
        } else if let Some(rows) = value["results"].as_array() {
            for row in rows {
                if let Some(path) = row["path"].as_str() {
                    note(path, &row["result"]);
                }
            }
        }
        if !stale.is_empty()
            && let Message::Tool(shown) = &mut view.to_mut()[index]
        {
            let paths = serde_json::json!(stale);
            shown.content.insert_str(0, &format!("{STALE}{paths}. Do not use as current content or for editing; re-read if needed.\n"));
        }
    }
}

/// Tells the model at a confirmed change that its earlier reads of the file are outdated.
/// The note depends only on earlier messages, so it stays the same in later requests.
/// Unlike [`annotate`], this leaves the reads themselves untouched.
pub(super) fn note_changes(messages: &[Message], view: &mut Cow<'_, [Message]>) {
    let mut calls = &[][..];
    let mut read = HashSet::new();
    for (index, message) in messages.iter().enumerate() {
        let result = match message {
            Message::Assistant(a) => {
                calls = &a.tool_calls;
                continue;
            }
            Message::Tool(result) => result,
            _ => continue,
        };
        let Some(call) = calls.iter().find(|c| c.id == result.tool_call_id) else {
            continue;
        };
        if matches!(call.name.as_str(), "read" | "read_batch") {
            read.extend(read_paths(call, &result.content));
            continue;
        }
        let mut outdated = changed_paths(call, &result.content);
        // Until the file is read again, the first note still holds.
        outdated.retain(|path| read.remove(path));
        if !outdated.is_empty()
            && let Message::Tool(shown) = &mut view.to_mut()[index]
        {
            pins::append(&mut shown.content, &outdated_note(&outdated));
        }
    }
}

fn outdated_note(paths: &[String]) -> String {
    let shown = &paths[..paths.len().min(OUTDATED_PATHS_LIMIT)];
    let more = match paths.len() - shown.len() {
        0 => String::new(),
        more => format!(" and {more} more"),
    };
    format!(
        "Files changed after you last read them: {}{more}. Do not use the earlier reads as current content or for editing; re-read if needed.",
        serde_json::json!(shown)
    )
}

fn read_paths(call: &ToolCall, content: &str) -> Vec<String> {
    let Ok(value) = serde_json::from_str::<Value>(content) else {
        return Vec::new();
    };
    let mut paths = Vec::new();
    let mut add = |path: Option<&str>, page: &Value| {
        if let Some(path) = path
            && has_content(page)
        {
            paths.push(path_key(path).to_owned());
        }
    };
    if call.name == "read" {
        let path = value["path"]
            .as_str()
            .or_else(|| call.arguments.get("path").and_then(Value::as_str));
        add(path, &value);
    } else if let Some(rows) = value["results"].as_array() {
        for row in rows {
            add(row["path"].as_str(), &row["result"]);
        }
    }
    paths
}

fn has_content(page: &Value) -> bool {
    page.get("error").is_none()
        && (page["lines"].is_array() || page["text"].is_string() || page["unchanged"] == true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn an_outdated_note_is_bounded() {
        let paths: Vec<_> = (0..20).map(|n| format!("{n}.rs")).collect();
        let note = outdated_note(&paths);
        assert!(note.contains("\"15.rs\"] and 4 more"));
        assert!(!note.contains("\"16.rs\""));
    }

    #[test]
    fn moves_invalidate_both_paths_and_partial_patches_only_written_paths() {
        let call = |name: &str, arguments: Value| ToolCall {
            id: "mutation".into(),
            name: name.into(),
            arguments: arguments.as_object().unwrap().clone(),
        };
        let moved = call("move", json!({"path":"./old.txt","destination":"new.txt"}));
        assert_eq!(
            changed_paths(
                &moved,
                r#"{"status":"moved","path":"./old.txt","destination":"new.txt"}"#
            ),
            ["old.txt", "new.txt"]
        );
        assert_eq!(
            changed_paths(
                &moved,
                r#"{"status":"published","path":"old.txt","history_error":"journal unavailable","retry_safe":false}"#
            ),
            ["old.txt", "new.txt"]
        );
        assert!(changed_paths(&moved, r#"{"error":"destination exists"}"#).is_empty());
        let patch = call("apply_patch", json!({}));
        assert_eq!(
            changed_paths(
                &patch,
                r#"{"status":"publication_failed","written":["a.txt"],"unchanged":["b.txt"],"failed":"c.txt"}"#
            ),
            ["a.txt"]
        );
    }
}
