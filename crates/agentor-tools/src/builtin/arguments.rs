//! Decode once. Only return structural information: serde errors can quote
//! arbitrary command bodies, source code or credentials supplied as values.
use std::{error::Error, io};

use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use serde_path_to_error::Segment;

#[derive(Debug, thiserror::Error)]
#[error("invalid tool arguments at {field}: {reason}")]
struct ArgumentError {
    field: String,
    reason: &'static str,
}

fn safe_key(key: &str) -> &str {
    if key.len() <= 64
        && !key.is_empty()
        && key.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
    {
        key
    } else {
        "?"
    }
}

/// Decode a tool request without reflecting rejected values in its response.
pub fn decode<T: DeserializeOwned>(args: Value) -> io::Result<T> {
    serde_path_to_error::deserialize(args).map_err(|error| {
        agentor_diagnostics::warn!(event = "tool_arguments_invalid");
        let mut field = String::new();
        for segment in error.path() {
            match segment {
                Segment::Seq { index } => field.push_str(&format!("[{index}]")),
                Segment::Map { key } => {
                    if !field.is_empty() {
                        field.push('.');
                    }
                    field.push_str(safe_key(key));
                }
                _ => break,
            }
        }
        let message = error.inner().to_string();
        let reason = if let Some(key) = message
            .strip_prefix("missing field `")
            .and_then(|s| s.strip_suffix('`'))
        {
            if !field.is_empty() {
                field.push('.');
            }
            field.push_str(safe_key(key));
            "missing required field"
        } else if message.starts_with("unknown field `") {
            "unknown field; remove it or check its spelling"
        } else if message.starts_with("unknown variant `") {
            "unsupported option; use a value from the schema"
        } else {
            "wrong type or value; check the field schema"
        };
        if field.is_empty() {
            field.push_str("arguments");
        }
        io::Error::new(io::ErrorKind::InvalidInput, ArgumentError { field, reason })
    })
}

/// Recognize the typed decode failure before generic filesystem diagnostics.
pub fn argument_error(error: &(dyn Error + 'static)) -> Option<Value> {
    let error = error
        .downcast_ref::<io::Error>()?
        .get_ref()?
        .downcast_ref::<ArgumentError>()?;
    Some(
        json!({"error":error.to_string(), "code":"invalid_arguments", "field":error.field, "reason":error.reason}),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde::Deserialize;

    #[derive(Debug, Deserialize)]
    #[allow(dead_code)]
    struct Edit {
        changes: Vec<Change>,
    }
    #[derive(Debug, Deserialize)]
    #[serde(deny_unknown_fields)]
    #[allow(dead_code)]
    struct Change {
        old: String,
        new: String,
    }

    #[test]
    fn reports_nested_field_without_echoing_values_or_source_as_keys() {
        for (change, expected) in [
            (json!({"old":"sensitive"}), "changes[1].new"),
            (json!({"old":"x","new":false}), "changes[1].new"),
            (
                json!({"old":"x","new":"sensitive","extra":0}),
                "changes[1].extra",
            ),
            (
                json!({"old":"x","new":"y","fn sensitive() {}":0}),
                "changes[1].?",
            ),
        ] {
            let error =
                decode::<Edit>(json!({"changes":[{"old":"A","new":"B"},change]})).unwrap_err();
            let data = argument_error(&error).unwrap();
            assert_eq!(data["field"], expected);
            assert!(!data.to_string().contains("sensitive"));
        }
    }
}
