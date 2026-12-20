use std::collections::{HashMap, HashSet};

use agentor_model::Message;
use serde_json::{Value, json};

#[cfg(test)]
#[path = "read_tests.rs"]
mod tests;

#[derive(Default)]
pub(super) struct Projection {
    pub replacements: Vec<(usize, String)>,
    pub examined_lines: usize,
    pub omitted_lines: usize,
    pub removed_bytes: usize,
}

/// Work newest-first, indexing the *returned* line identity rather than the
/// requested range. Multiple later reads can collectively cover an earlier
/// page. No pairwise range scans, and no storage proportional to line numbers.
pub(super) fn project(messages: &[Message], latest: usize) -> Projection {
    let mut projection = Projection::default();
    let mut seen = HashMap::new();
    let mut end = messages.len();
    for (start, message) in messages.iter().enumerate().rev() {
        let Message::Assistant(assistant) = message else {
            continue;
        };
        let calls: HashMap<_, _> = assistant
            .tool_calls
            .iter()
            .map(|c| (c.id.as_str(), c))
            .collect();
        for (offset, message) in messages[start + 1..end].iter().enumerate().rev() {
            let Message::Tool(result) = message else {
                continue;
            };
            let Some(call) = calls.get(result.tool_call_id.as_str()) else {
                continue;
            };
            for path in super::freshness::changed_paths(call, &result.content) {
                seen.remove(&path);
            }
            let index = start + 1 + offset;
            let keep = index >= latest;
            let mut value: Value = match call.name.as_str() {
                "read" | "read_batch" => match serde_json::from_str(&result.content) {
                    Ok(value) => value,
                    Err(_) => continue,
                },
                _ => continue,
            };
            let before = projection.omitted_lines;
            if call.name == "read" {
                if call.arguments.get("for_edit").and_then(Value::as_bool) != Some(true)
                    && !call.arguments.contains_key("snapshot_id")
                    && let Some(path) = call.arguments.get("path").and_then(Value::as_str)
                {
                    page(path, &mut value, keep, &mut seen, &mut projection);
                }
            } else if let Some(rows) = value.get_mut("results").and_then(Value::as_array_mut) {
                for row in rows.iter_mut().rev() {
                    if let Some(path) = row.get("path").and_then(Value::as_str).map(str::to_owned)
                        && let Some(result) = row.get_mut("result")
                    {
                        page(&path, result, keep, &mut seen, &mut projection);
                    }
                }
            }
            if projection.omitted_lines != before {
                let compact = value.to_string();
                if compact.len() < result.content.len() {
                    projection.removed_bytes += result.content.len() - compact.len();
                    projection.replacements.push((index, compact));
                } else {
                    projection.omitted_lines = before;
                }
            }
        }
        end = start;
    }
    projection
}

type Observations = HashMap<String, HashMap<u64, HashSet<String>>>;

fn page(
    path: &str,
    value: &mut Value,
    keep: bool,
    seen: &mut Observations,
    projection: &mut Projection,
) {
    // Snapshot IDs encode an edit range as well as a version. Do not infer that
    // a plain read authorizes the same edits. Leave directory and error results
    // and partial physical lines untouched.
    if value.get("snapshot_id").is_some() || value.get("error").is_some() {
        return;
    }
    let Some(lines) = value.get_mut("lines").and_then(Value::as_array_mut) else {
        return;
    };
    let observations = seen
        .entry(super::freshness::path_key(path).to_owned())
        .or_default();
    let before = lines.len();
    lines.retain(|line| {
        projection.examined_lines += 1;
        let (Some(number), Some(text), Some(false)) = (
            line.get("number").and_then(Value::as_u64),
            line.get("text").and_then(Value::as_str),
            line.get("truncated").and_then(Value::as_bool),
        ) else {
            return true;
        };
        // Unknown fields may encode offsets or other version metadata.
        if line.as_object().is_none_or(|fields| fields.len() != 3) {
            return true;
        }
        let versions = observations.entry(number).or_default();
        if versions.contains(text) {
            return keep;
        }
        versions.insert(text.to_owned());
        true
    });
    let omitted = before - lines.len();
    if omitted != 0 {
        value["lines_in_other_reads"] = json!(omitted);
        projection.omitted_lines += omitted;
    }
}
