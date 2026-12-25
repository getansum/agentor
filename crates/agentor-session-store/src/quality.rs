//! On-demand counters over the dialogue and the recorded commands. Never export payloads.
use super::{ExternalAction, ExternalActionKind, ExternalActionStatus};
use agentor_model::{Message, ToolCall};
use serde::Serialize;
use serde_json::Value;
use std::collections::{BTreeMap, HashMap, HashSet};

#[derive(Default, Serialize)]
pub struct ToolQuality {
    calls: usize,
    explicit_errors: usize,
    command_attempts: usize,
    unsuccessful_commands: usize,
    repeated_commands_after_failure: usize,
    process_observations: usize,
    unlinked_process_observations: usize,
    running_polls: usize,
    verify_retries: usize,
    recovered_writes: usize,
    by_tool: BTreeMap<&'static str, usize>,
}

fn command_failed(status: ExternalActionStatus) -> bool {
    matches!(
        status,
        ExternalActionStatus::Exited { success: false, .. }
            | ExternalActionStatus::TimedOut
            | ExternalActionStatus::Failed
    )
}

fn command_signature(call: &ToolCall) -> String {
    // Compare exact arguments, not interpreted shell text. Object key order is immaterial.
    let mut args = Value::Object(call.arguments.clone());
    args.sort_all_objects();
    format!("{}:{args}", call.name)
}

/// Aggregates the dialogue and the attempts recorded on a conversation's
/// tape. A session stopped at a question counts the calls of the step that
/// asked it.
pub fn of_tape(tape: &crate::SessionTape) -> Result<ToolQuality, crate::ExternalActionError> {
    let restored = tape.restore().map_err(crate::ExternalActionError::Read)?;
    let history = restored.question_history.unwrap_or(restored.history);
    let actions = crate::ExternalActions::new(tape.clone()).actions()?;
    Ok(summarize(&history.messages, &actions))
}

pub fn summarize(history: &[Message], actions: &[ExternalAction]) -> ToolQuality {
    let mut report = ToolQuality::default();
    let mut attempt_by_call = HashMap::new();
    let attempts: HashMap<_, _> = actions
        .iter()
        .filter(|action| {
            matches!(
                action.kind,
                ExternalActionKind::Exec | ExternalActionKind::Shell
            ) && action.tool_call_id.is_some()
        })
        .map(|action| {
            if command_failed(action.status) {
                report.unsuccessful_commands += 1;
            }
            if let Some(call) = action.tool_call_id.as_deref() {
                // Without a unique call-to-attempt mapping, do not guess across turns.
                attempt_by_call
                    .entry(call)
                    .and_modify(|id| *id = None)
                    .or_insert(Some(action.number()));
            }
            (action.number(), action.status)
        })
        .collect();
    report.command_attempts = attempts.len();
    let mut pending = HashMap::new();
    let mut signatures = HashMap::new();
    let mut outcomes = HashMap::new();
    let mut failed_paths = HashSet::new();
    let mut failed_verify = false;
    for message in history {
        match message {
            Message::Assistant(reply) => {
                for call in &reply.tool_calls {
                    pending.insert(&call.id, call);
                    report.calls += 1;
                    if matches!(call.name.as_str(), "shell" | "exec")
                        && let Some(&Some(attempt)) = attempt_by_call.get(call.id.as_str())
                    {
                        let signature = command_signature(call);
                        if outcomes
                            .get(&signature)
                            .is_some_and(|&(earlier, failed)| earlier < attempt && failed)
                        {
                            report.repeated_commands_after_failure += 1;
                        }
                        signatures.insert(attempt, signature);
                    }
                    let name = match call.name.as_str() {
                        "write" => "write",
                        "read" => "read",
                        "edit" => "edit",
                        "grep" => "grep",
                        "glob" => "glob",
                        "session_goal" => "session_goal",
                        "shell" => "shell",
                        "exec" => "exec",
                        "process_status" => "process_status",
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
                let attempt = data["attempt_id"]
                    .as_i64()
                    .or_else(|| data["diagnostics"]["attempt_id"].as_i64());
                let command = matches!(call.name.as_str(), "shell" | "exec");
                let observation = matches!(
                    call.name.as_str(),
                    "process_status" | "process_output" | "process_wait"
                );
                let observed_attempt = if command {
                    // Older foreground results may not carry an explicit attempt ID.
                    attempt_by_call
                        .get(call.id.as_str())
                        .copied()
                        .flatten()
                        .filter(|id| attempt.is_none_or(|reported| reported == *id))
                } else if observation {
                    attempt
                } else {
                    None
                };
                if let Some(id) = observed_attempt
                    && let (Some(signature), Some(&status), Some(success)) = (
                        signatures.get(&id),
                        attempts.get(&id),
                        data["success"].as_bool(),
                    )
                    && ((!success && command_failed(status))
                        || (success
                            && matches!(
                                status,
                                ExternalActionStatus::Exited { success: true, .. }
                            )))
                    && outcomes
                        .get(signature)
                        .is_none_or(|&(previous, _)| previous <= id)
                {
                    outcomes.insert(signature.clone(), (id, !success));
                }
                match call.name.as_str() {
                    "process_status" | "process_output" | "process_wait" => {
                        report.process_observations += 1;
                        if !attempt.is_some_and(|id| attempts.contains_key(&id)) {
                            report.unlinked_process_observations += 1;
                        }
                        if call.name != "process_wait"
                            && data["status"]
                                .as_str()
                                .is_some_and(|s| s.eq_ignore_ascii_case("running"))
                        {
                            report.running_polls += 1;
                        }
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
                signatures.clear();
                outcomes.clear();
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
    fn one_failed_attempt_and_three_observations() {
        let mut history = Vec::new();
        for (i, (name, data)) in [
            ("shell", json!({"status":"queued","id":4})),
            ("process_status", json!({"attempt_id":7,"success":false})),
            (
                "process_output",
                json!({"diagnostics":{"attempt_id":7},"success":false}),
            ),
            ("process_wait", json!({"id":4,"success":false})),
        ]
        .into_iter()
        .enumerate()
        {
            let id = i.to_string();
            history.push(
                serde_json::from_value(
                    json!({"role":"assistant","tool_calls":[{"id":id,"name":name,"arguments":{}}]}),
                )
                .unwrap(),
            );
            history.push(
                serde_json::from_value(
                    json!({"role":"tool","tool_call_id":id,"content":data.to_string()}),
                )
                .unwrap(),
            );
        }
        let action = action(7, "0", false);
        let report = summarize(&history, std::slice::from_ref(&action));
        assert_eq!(report.command_attempts, 1);
        assert_eq!(report.unsuccessful_commands, 1);
        assert_eq!(report.process_observations, 3);
        assert_eq!(report.unlinked_process_observations, 1);
        assert_eq!(report.repeated_commands_after_failure, 0);

        // The durable outcome survives even if the turn containing the call was not saved.
        assert_eq!(summarize(&[], &[action]).unsuccessful_commands, 1);
        assert_eq!(summarize(&history, &[]).unsuccessful_commands, 0);
    }

    fn action(id: i64, call: &str, success: bool) -> ExternalAction {
        ExternalAction {
            id: agentor_protocol::AttemptId(format!("attempt-{id}")),
            seq: agentor_protocol::RecordSeq(id.cast_unsigned()),
            kind: ExternalActionKind::Shell,
            execution: super::super::ExternalActionExecution::Background,
            executor: None,
            command_id: None,
            tool_call_id: Some(call.into()),
            question_id: None,
            opened_question_id: None,
            parent_id: None,
            workflow_step: None,
            publication: None,
            goal: None,
            status: ExternalActionStatus::Exited {
                exit_code: Some(i64::from(!success)),
                success,
            },
            agent_reply: None,
            reply_bytes: None,
            conversation: None,
            timeout_reason: None,
        }
    }

    fn call(id: &str, name: &str, arguments: Value) -> Value {
        json!({"id":id,"name":name,"arguments":arguments})
    }

    fn step(history: &mut Vec<Message>, calls: Vec<Value>) {
        history
            .push(serde_json::from_value(json!({"role":"assistant","tool_calls":calls})).unwrap());
    }

    fn result(history: &mut Vec<Message>, id: &str, data: Value) {
        history.push(
            serde_json::from_value(
                json!({"role":"tool","tool_call_id":id,"content":data.to_string()}),
            )
            .unwrap(),
        );
    }

    #[test]
    fn repeats_only_after_visible_failure_and_stops_after_success() {
        let mut history = Vec::new();
        let shell = |id| {
            call(
                id,
                "shell",
                json!({"script":"private command","background":true}),
            )
        };
        step(&mut history, vec![shell("initial"), shell("same_batch")]);
        result(&mut history, "initial", json!({"status":"queued","id":1}));
        step(&mut history, vec![shell("before_observation")]);
        step(
            &mut history,
            vec![
                call("wait", "process_wait", json!({"id":1})),
                shell("wait_batch"),
            ],
        );
        result(
            &mut history,
            "wait",
            json!({"attempt_id":10,"success":false}),
        );
        step(
            &mut history,
            vec![
                shell("retry"),
                call("changed", "shell", json!({"script":"different"})),
            ],
        );
        result(&mut history, "retry", json!({"success":true}));
        step(
            &mut history,
            vec![call("old", "process_output", json!({"id":1}))],
        );
        result(
            &mut history,
            "old",
            json!({"diagnostics":{"attempt_id":10},"success":false}),
        );
        step(&mut history, vec![shell("after_success")]);
        let actions = [
            action(10, "initial", false),
            action(11, "same_batch", false),
            action(12, "before_observation", false),
            action(13, "wait_batch", false),
            action(14, "retry", true),
            action(15, "changed", true),
            action(16, "after_success", true),
        ];
        let report = summarize(&history, &actions);
        assert_eq!(report.repeated_commands_after_failure, 1);
        assert_eq!(report.process_observations, 2);
        assert!(
            !serde_json::to_string(&report)
                .unwrap()
                .contains("private command")
        );
    }

    #[test]
    fn foreground_failure_does_not_carry_into_a_new_user_turn() {
        let mut history = Vec::new();
        let shell = |id| call(id, "shell", json!({"script":"cargo lint"}));
        step(&mut history, vec![shell("first")]);
        result(&mut history, "first", json!({"success":false}));
        step(&mut history, vec![shell("second")]);
        result(&mut history, "second", json!({"success":false}));
        history.push(serde_json::from_value(json!({"role":"user","content":"retry"})).unwrap());
        step(&mut history, vec![shell("third")]);
        let actions = [
            action(1, "first", false),
            action(2, "second", false),
            action(3, "third", false),
        ];
        assert_eq!(
            summarize(&history, &actions).repeated_commands_after_failure,
            1
        );
    }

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
        let report = summarize(&history, &[]);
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
