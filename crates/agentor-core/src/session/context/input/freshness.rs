//! Request-only freshness inferred from confirmed workspace tool results.
use std::{
    borrow::Cow,
    collections::{BTreeSet, HashSet},
};

use agentor_model::{Message, ToolCall};
use serde_json::Value;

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
            if changed.contains(path_key(path))
                && page.get("error").is_none()
                && (page["lines"].is_array()
                    || page["text"].is_string()
                    || page["unchanged"] == true)
            {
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

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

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
