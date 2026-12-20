//! Compare recorded request bodies, not workspace files or reconstructed history.
use serde_json::Value;
use similar::{ChangeTag, DiffTag, TextDiff};
use std::{fmt::Write, time::Duration};

/// Called on a background executor after both artifacts were explicitly requested.
pub fn compare(before: &[u8], after: &[u8]) -> String {
    if before.len().max(after.len()) > 8 * 1024 * 1024 {
        return "Request exceeds the 8 MiB comparison limit. Inspect it separately.".into();
    }
    let (Some(a), Some(b)) = (Request::parse(before), Request::parse(after)) else {
        return "Unsupported request. Choose two chat or Responses snapshots.".into();
    };
    let mut out = String::new();
    for (label, x, y) in [
        ("Instructions", &a.instructions, &b.instructions),
        ("Messages", &a.messages, &b.messages),
        ("Tool definitions", &a.tools, &b.tools),
    ] {
        if x == y {
            continue;
        }
        let _ = writeln!(out, "{label} · {} → {}", x.len(), y.len());
        // Align complete items first so that a removed prefix does not mark
        // every later message as edited. IDs distinguish adjacent tool results.
        let keys = |items: &[Value]| items.iter().map(Value::to_string).collect::<Vec<_>>();
        let left = keys(x);
        let right = keys(y);
        let left: Vec<_> = left.iter().map(String::as_str).collect();
        let right: Vec<_> = right.iter().map(String::as_str).collect();
        let diff = TextDiff::configure()
            .timeout(Duration::from_millis(250))
            .diff_slices(&left, &right);
        for op in diff.ops() {
            if op.tag() == DiffTag::Equal {
                continue;
            }
            let old = op.old_range();
            let new = op.new_range();
            if old.len() == 1
                && new.len() == 1
                && identity(&x[old.start]) == identity(&y[new.start])
            {
                let (from, to) = (&x[old.start], &y[new.start]);
                let _ = writeln!(
                    out,
                    "~ #{} → #{} {}",
                    old.start + 1,
                    new.start + 1,
                    identity(from)
                );
                let (from, to) = (render(from), render(to));
                let lines = TextDiff::configure()
                    .timeout(Duration::from_millis(50))
                    .diff_lines(&from, &to);
                for change in lines
                    .iter_all_changes()
                    .filter(|c| c.tag() != ChangeTag::Equal)
                {
                    let _ = writeln!(
                        out,
                        "{} {}",
                        change.tag(),
                        change.value().trim_end_matches('\n')
                    );
                }
            } else {
                for (mark, items, range) in [("-", x, old), ("+", y, new)] {
                    for i in range {
                        let _ = writeln!(out, "{mark} #{} {}", i + 1, identity(&items[i]));
                        for line in render(&items[i]).lines() {
                            let _ = writeln!(out, "{mark} {line}");
                        }
                    }
                }
            }
        }
    }
    if out.is_empty() {
        "No changes to instructions, messages or tools.".into()
    } else {
        out
    }
}

struct Request {
    instructions: Vec<Value>,
    messages: Vec<Value>,
    tools: Vec<Value>,
}
impl Request {
    fn parse(bytes: &[u8]) -> Option<Self> {
        let mut v: Value = serde_json::from_slice(bytes).ok()?;
        let obj = v.as_object_mut()?;
        let messages = match obj.remove("messages").or_else(|| obj.remove("input"))? {
            Value::Array(items) if items.iter().all(Value::is_object) => items,
            Value::String(text) => vec![Value::String(text)],
            _ => return None,
        };
        let tools = match obj.remove("tools") {
            Some(Value::Array(items)) => items,
            None | Some(Value::Null) => vec![],
            _ => return None,
        };
        Some(Self {
            instructions: obj
                .remove("instructions")
                .filter(|v| !v.is_null())
                .into_iter()
                .collect(),
            messages,
            tools,
        })
    }
}
fn identity(item: &Value) -> String {
    let kind = item["role"]
        .as_str()
        .or_else(|| item["type"].as_str())
        .unwrap_or("text");
    let id = [
        &item["tool_call_id"],
        &item["call_id"],
        &item["name"],
        &item["function"]["name"],
    ]
    .into_iter()
    .find_map(Value::as_str);
    match id {
        Some(id) => format!("{kind} · {id}"),
        None => kind.into(),
    }
}
fn render(item: &Value) -> String {
    if let Some(text) = item.as_str() {
        return text.into();
    }
    let mut item = item.clone();
    // Keep metadata (including tool calls) while exposing real line breaks in file excerpts.
    for key in ["content", "output", "description"] {
        if item[key].is_string() {
            let text = item[key].take();
            return format!("{item}\n{key}:\n{}", text.as_str().unwrap_or_default());
        }
    }
    format!("{item:#}")
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn aligns_repeated_messages_and_omits_unchanged_context() {
        let d=compare(br#"{"instructions":"old","messages":[{"role":"system","content":"obsolete"},{"role":"user","content":"same"},{"role":"user","content":"same"}]}"#,br#"{"instructions":"new","messages":[{"role":"user","content":"same"},{"role":"user","content":"same"},{"role":"assistant","content":"added"}]}"#);
        assert!(
            d.contains("- old")
                && d.contains("+ new")
                && d.contains("- obsolete")
                && d.contains("+ added")
                && !d.contains("same"),
            "{d}"
        );
    }
    #[test]
    fn diff_file_lines_in_tool_results_for_chat_and_responses() {
        for body in [
            r#"{"messages":[{"role":"tool","tool_call_id":"read1","content":"file.rs\nold"}]}"#,
            r#"{"input":[{"type":"function_call_output","call_id":"read1","output":"file.rs\nold"}]}"#,
        ] {
            let d = compare(body.as_bytes(), body.replace("old", "new").as_bytes());
            assert!(
                d.contains("read1")
                    && d.contains("- old")
                    && d.contains("+ new")
                    && !d.contains("file.rs"),
                "{d}"
            );
        }
    }
}
