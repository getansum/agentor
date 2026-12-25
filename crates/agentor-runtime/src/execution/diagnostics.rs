//! Model-facing recovery metadata. This is advisory: never replay an operation
//! or change authorization, publication or goal state here.
use std::{error::Error, io};

use agentor_model::ToolCall;
use agentor_tools::builtin;
use serde_json::{Value, json};

pub(super) fn failure(call: &ToolCall, error: &(dyn Error + 'static)) -> Value {
    let path = call.arguments.get("path").and_then(Value::as_str);
    builtin::argument_error(error)
        .or_else(|| builtin::file_error(&call.name, path, error))
        .unwrap_or_else(|| {
            let code = match error.downcast_ref::<io::Error>().map(io::Error::kind) {
                Some(io::ErrorKind::PermissionDenied) => "permission_denied",
                Some(io::ErrorKind::NotFound) => "not_found",
                Some(io::ErrorKind::InvalidInput) => "invalid_input",
                Some(io::ErrorKind::TimedOut) => "timeout",
                Some(io::ErrorKind::Unsupported) => "unsupported",
                _ => "tool_failed",
            };
            json!({"error":error.to_string(), "code":code})
        })
}

/// Preserve specific recovery instructions, including a tool's retry veto.
pub(super) fn enrich(data: &mut Value) {
    if data.get("error").is_none() {
        return;
    }
    let (category, retry) = match data["code"].as_str() {
        Some(
            "invalid_input"
            | "invalid_arguments"
            | "invalid_replacement"
            | "unknown_recipient"
            | "invalid_recipient"
            | "ambiguous_match",
        ) => ("arguments", "correct_arguments"),
        Some("permission_denied" | "hook_denied") => ("permission", "do_not_retry"),
        Some("snapshot_unavailable") => ("state", "after_refresh"),
        Some("already_exists" | "stale_read") => ("conflict", "after_refresh"),
        Some("not_found" | "not_a_directory" | "unknown_item") => {
            ("not_found", "correct_arguments")
        }
        Some("wrong_workflow" | "item_unavailable") => ("state", "after_refresh"),
        Some("goal_dependencies" | "goal_rejected" | "item_blocked") => {
            ("dependency", "after_dependency")
        }
        Some("unsupported") => ("unsupported", "do_not_retry"),
        Some("blocked" | "timeout" | "network_error" | "rate_limited" | "paused") => {
            ("external", "inspect_before_retry")
        }
        _ => ("unknown", "inspect_before_retry"),
    };
    let retry = if data["retry_safe"] == false {
        "do_not_retry"
    } else {
        retry
    };
    if let Some(fields) = data.as_object_mut() {
        fields.entry("code").or_insert_with(|| json!("tool_failed"));
        fields.entry("category").or_insert_with(|| json!(category));
        fields.entry("retry").or_insert_with(|| json!(retry));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preserves_specific_recovery_and_distinguishes_failed_commands() {
        let mut err = json!({"error":"changed", "code":"stale_read", "next_call":{"name":"read"}});
        enrich(&mut err);
        assert_eq!(err["category"], "conflict");
        assert_eq!(err["retry"], "after_refresh");
        assert_eq!(err["next_call"]["name"], "read");
        let mut invalid = json!({"error":"x","retry_safe":false});
        enrich(&mut invalid);
        assert_eq!(invalid["retry"], "do_not_retry");
        let mut unsupported = json!({"error":"x","code":"unsupported"});
        enrich(&mut unsupported);
        assert_eq!(unsupported["retry"], "do_not_retry");
        let mut command = json!({"success":false,"exit_code":101});
        enrich(&mut command);
        assert!(command.get("retry").is_none());
    }
}
