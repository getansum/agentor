//! On-demand counters over retained history. Never export payloads or model-supplied names.
use agentor_model::Message;
use serde::Serialize;
use serde_json::Value;
use std::collections::{BTreeMap, HashMap, HashSet};

#[derive(Default, Serialize)]
pub struct ToolQuality {
    calls: usize,
    explicit_errors: usize,
    unsuccessful_commands: usize,
    running_polls: usize,
    verify_retries: usize,
    recovered_writes: usize,
    by_tool: BTreeMap<&'static str, usize>,
}

pub(super) fn summarize(history: &[Message]) -> ToolQuality {
    let mut report = ToolQuality::default();
    let mut pending = HashMap::new();
    let mut failed_paths = HashSet::new();
    let mut failed_verify = false;
    for message in history {
        match message {
            Message::Assistant(reply) => {
                for call in &reply.tool_calls {
                    pending.insert(&call.id, call);
                    report.calls += 1;
                    let name = match call.name.as_str() {
                        "write" => "write",
                        "read" => "read",
                        "edit" => "edit",
                        "grep" => "grep",
                        "glob" => "glob",
                        "session_goal" => "session_goal",
                        "shell" => "shell",
                        "exec" => "exec",
                        "process_output" => "process_output",
                        "process_wait" => "process_wait",
                        "tool_search" => "tool_search",
                        "mcp_call" => "mcp_call",
                        "mcp_result" => "mcp_result",
                        "mcp_read_resource" => "mcp_read_resource",
                        _ => "other",
                    };
                    *report.by_tool.entry(name).or_default() += 1;
                }
            }
            Message::Tool(result) => {
                let Some(call) = pending.remove(&result.tool_call_id) else {
                    continue;
                };
                let Ok(data) = serde_json::from_str::<Value>(&result.content) else {
                    continue;
                };
                let error = !data["error"].is_null();
                report.explicit_errors += usize::from(error);
                match call.name.as_str() {
                    "process_output"
                        if data["status"]
                            .as_str()
                            .is_some_and(|s| s.eq_ignore_ascii_case("running")) =>
                    {
                        report.running_polls += 1
                    }
                    "exec" | "shell" | "process_output" | "process_wait"
                        if data["success"] == false =>
                    {
                        report.unsuccessful_commands += 1
                    }
                    "session_goal"
                        if call.arguments.get("action").and_then(Value::as_str)
                            == Some("verify") =>
                    {
                        report.verify_retries += usize::from(failed_verify);
                        failed_verify = error;
                    }
                    "write" => {
                        if let Some(path) = call.arguments.get("path").and_then(Value::as_str) {
                            if error {
                                failed_paths.insert(path);
                            } else if !data["status"].is_null() && failed_paths.remove(path) {
                                report.recovered_writes += 1;
                            }
                        }
                    }
                    _ => {}
                }
            }
            Message::User { .. } | Message::UserMedia { .. } => {
                failed_verify = false;
                failed_paths.clear();
            }
            _ => {}
        }
    }
    report
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn counts_recovery_without_exporting_untrusted_data() {
        let mut history = Vec::new();
        for (id, (name, data)) in [
            ("write", json!({"error":"secret"})),
            ("write", json!({"status":"created"})),
            ("session_goal", json!({"error":"secret"})),
            ("session_goal", json!({})),
            ("process_output", json!({"status":"Running"})),
            ("secret", json!({})),
        ]
        .into_iter()
        .enumerate()
        {
            history.push(serde_json::from_value(json!({"role":"assistant","tool_calls":[{"id":id.to_string(),"name":name,"arguments":{"path":"secret","action":"verify"}}]})).unwrap());
            history.push(
                serde_json::from_value(
                    json!({"role":"tool","tool_call_id":id.to_string(),"content":data.to_string()}),
                )
                .unwrap(),
            );
        }
        let report = summarize(&history);
        assert_eq!(
            (
                report.calls,
                report.explicit_errors,
                report.recovered_writes,
                report.verify_retries,
                report.running_polls
            ),
            (6, 2, 1, 1, 1)
        );
        assert!(!serde_json::to_string(&report).unwrap().contains("secret"));
    }
}
