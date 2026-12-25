//! Exact repeats in the active turn only. Never infer equivalent shell commands.
use std::collections::HashMap;

use agentor_model::Message;
use serde_json::{Value, json};

#[cfg(test)]
mod tests;

/// Keep the newest batch verbatim and point directly at the newest matching call.
pub(super) fn project(messages: &[Message], latest: usize) -> Vec<(usize, String)> {
    let mut replacements = Vec::new();
    let mut seen = HashMap::new();
    let mut calls = &[][..];
    let mut candidates = Vec::new();
    for (index, message) in messages.iter().enumerate() {
        match message {
            Message::Assistant(a) => calls = &a.tool_calls,
            Message::Tool(result) if result.images.is_empty() && result.content.len() > 512 => {
                let Some(call) = calls.iter().find(|c| c.id == result.tool_call_id) else {
                    continue;
                };
                if matches!(call.name.as_str(), "grep" | "glob" | "shell" | "exec") {
                    candidates.push((index, call, result));
                }
            }
            _ => {}
        }
    }
    if candidates.len() < 2 {
        return replacements;
    }
    for (index, call, result) in candidates.into_iter().rev() {
        let Ok(mut data) = serde_json::from_str::<Value>(&result.content) else {
            continue;
        };
        if data.get("error").is_some() {
            continue;
        }
        let mut summary = json!({"output_omitted":true,"truncated":false});
        if matches!(call.name.as_str(), "shell" | "exec") {
            if data["status"] != "exited"
                || !data["exit_code"].is_i64()
                || !data["success"].is_boolean()
                || ["stdout", "stderr"].iter().any(|field| {
                    !data[field]["text"].is_string()
                        || data[field]["truncated"] != false
                        || data[field]["reached_eof"] != true
                })
            {
                continue;
            }
            // Attempt-specific metadata stays with the original result, not the shared streams.
            if let Some(fields) = data.as_object_mut() {
                // Also in `diagnostics`.
                fields.remove("attempt_id");
            }
            for key in ["elapsed_ms", "diagnostics"] {
                if let Some(value) = data.as_object_mut().and_then(|obj| obj.remove(key)) {
                    summary[key] = value;
                }
            }
            for key in ["status", "exit_code", "success", "id"] {
                if let Some(value) = data.get(key) {
                    summary[key] = value.clone();
                }
            }
        } else if data["truncated"] != false
            || !["paths", "lines", "counts"]
                .iter()
                .any(|key| data[key].is_array())
        {
            continue;
        }
        let key = (call.name.as_str(), &call.arguments, data);
        let newest = seen.entry(key).or_insert(call.id.as_str());
        if index < latest && *newest != call.id {
            summary["same_output_as_later_call"] = json!(*newest);
            let text = summary.to_string();
            if text.len() < result.content.len() {
                replacements.push((index, text));
            }
        }
    }
    replacements
}
