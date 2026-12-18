use std::{error::Error, io};

use agentor_model::ToolDefinition;
use serde::Deserialize;
use serde_json::{Value, json};

use super::OUTPUT_LIMIT;
use crate::journal::{ExternalActionAttempt, ExternalActions};

pub(crate) const WORKER_PREVIEW_CHARS: usize = 8000;

pub(crate) fn retain_worker_reply(attempt: &mut ExternalActionAttempt, text: &str) -> String {
    let Some((boundary, _)) = text.char_indices().nth(WORKER_PREVIEW_CHARS) else {
        return text.to_owned();
    };
    if let Err(error) = attempt.retain_diagnostic("reply", true, text.as_bytes()) {
        tracing::warn!(event = "worker_diagnostic_not_retained", attempt_id = attempt.id(), %error);
    }
    text[..boundary].to_owned()
}

pub(crate) const DIAGNOSTIC_TOOL: &str = "diagnostic_output";

pub(crate) fn diagnostic_tool() -> serde_json::Result<ToolDefinition> {
    serde_json::from_value(json!({
        "name": DIAGNOSTIC_TOOL,
        "description": "Read retained stdout, stderr, or a worker reply from this session without repeating the command or worker turn. Use attempt_id from diagnostics or reply_diagnostics. Repeat with next_cursor until null.",
        "parameters": {
            "type": "object", "required": ["attempt_id", "stream"], "additionalProperties": false,
            "properties": {
                "attempt_id": {"type": "integer", "minimum": 1},
                "stream": {"type": "string", "enum": ["stdout", "stderr", "reply"]},
                "cursor": {"type": "integer", "minimum": 0, "description": "Byte cursor returned by the preceding page; defaults to zero."}
            }
        }
    }))
}

#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
enum Stream {
    Stdout,
    Stderr,
    Reply,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    attempt_id: i64,
    stream: Stream,
    #[serde(default)]
    cursor: u64,
}

pub(crate) fn read_diagnostic(
    scope: &ExternalActions,
    args: Value,
) -> Result<Value, Box<dyn Error>> {
    let Request {
        attempt_id,
        stream,
        cursor,
    } = serde_json::from_value(args)?;
    let stream = match stream {
        Stream::Stdout => "stdout",
        Stream::Stderr => "stderr",
        Stream::Reply => "reply",
    };
    let (mut page, total_bytes, complete) = scope
        .diagnostic_page(attempt_id, stream, cursor, OUTPUT_LIMIT)?
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                "diagnostic unavailable in this session (missing or expired)",
            )
        })?;
    // Keep a UTF-8 sequence split at the page boundary for the next page. The
    // cursor advances in raw bytes even for non-UTF-8 command output.
    if cursor + (page.len() as u64) < total_bytes {
        let mut remaining = page.as_slice();
        while let Err(error) = std::str::from_utf8(remaining) {
            match error.error_len() {
                Some(bytes) => remaining = &remaining[error.valid_up_to() + bytes..],
                None => {
                    page.truncate(page.len() - remaining.len() + error.valid_up_to());
                    break;
                }
            }
        }
    }
    let end = cursor + page.len() as u64;
    Ok(json!({
        "attempt_id": attempt_id, "stream": stream,
        "cursor": cursor, "next_cursor": (end < total_bytes).then_some(end),
        "total_bytes": total_bytes, "complete": complete,
        "text": String::from_utf8_lossy(&page),
    }))
}
