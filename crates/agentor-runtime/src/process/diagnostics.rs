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
        agentor_diagnostics::warn!(event = "worker_diagnostic_not_retained", attempt_id = attempt.id(), %error);
    }
    text[..boundary].to_owned()
}

pub(crate) const PROCESS_LOG: &str = "process_log";
pub(crate) const AGENT_REPLY: &str = "agent_reply";
pub(crate) const LEGACY_OUTPUT: &str = "diagnostic_output";

const DEFAULT_READ_BYTES: usize = 8 * 1024;
const TAIL_BYTES: usize = 16 * 1024;
const DEFAULT_LINES: usize = 40;
const MAX_LINES: usize = 200;
const SEARCH_BYTES: usize = 16 * 1024 * 1024;
const MAX_QUERY_BYTES: usize = 256;
const DEFAULT_MATCHES: usize = 20;
const MAX_MATCHES: usize = 50;
const DEFAULT_CONTEXT_BYTES: usize = 40;
const MAX_CONTEXT_BYTES: usize = 128;

pub(crate) fn output_tool(reply: bool) -> serde_json::Result<ToolDefinition> {
    let mut definition = json!({
        "name": if reply { AGENT_REPLY } else { PROCESS_LOG },
        "description": if reply {
            "Read, tail, or search a saved agent reply without rerunning the agent. Use attempt_id from reply_diagnostics. Continue with next_cursor."
        } else {
            "Read, tail, or search this session's live or saved command output without rerunning it. Use attempt_id from diagnostics and select stdout or stderr. Continue with next_cursor; at live EOF the cursor can stay the same. To follow a tail, use next_cursor in read mode."
        },
        "parameters": {
            "type": "object", "required": ["attempt_id", "stream"], "additionalProperties": false,
            "properties": {
                "attempt_id": {"type": "integer", "minimum": 1},
                "stream": {"type": "string", "enum": ["stdout", "stderr"], "description": "Select standard output or standard error."},
                "mode": {"type": "string", "enum": ["read", "tail", "search"], "default": "read", "description": "Read a byte page, show the last lines within 16 KiB, or search up to 16 MiB per call. Search scan_status is exhausted, scan_limit, or match_limit; exhausted on a live stream means no more matches in the bytes currently available."},
                "cursor": {"type": "integer", "minimum": 0, "description": "Byte cursor for read or search; defaults to zero. For search reuse next_cursor with the same query. Tail does not use cursor."},
                "bytes": {"type": "integer", "minimum": 4, "maximum": OUTPUT_LIMIT, "default": DEFAULT_READ_BYTES, "description": "Read mode page size in raw bytes."},
                "lines": {"type": "integer", "minimum": 1, "maximum": MAX_LINES, "default": DEFAULT_LINES, "description": "Number of last lines for tail mode."},
                "query": {"type": "string", "description": "Required in search mode: non-empty case-sensitive literal, at most 256 UTF-8 bytes; no regular expressions."},
                "max_matches": {"type": "integer", "minimum": 1, "maximum": MAX_MATCHES, "default": DEFAULT_MATCHES, "description": "Maximum matches returned in one search page."},
                "context_bytes": {"type": "integer", "minimum": 0, "maximum": MAX_CONTEXT_BYTES, "default": DEFAULT_CONTEXT_BYTES, "description": "Maximum bytes on each side of each search match; snippets may be clipped at the scan boundary."}
            }
        }
    });
    if reply {
        definition["parameters"]["required"] = json!(["attempt_id"]);
        if let Some(properties) = definition["parameters"]["properties"].as_object_mut() {
            properties.remove("stream");
        }
    }
    serde_json::from_value(definition)
}

pub(crate) fn output_args(name: &str, mut args: Value) -> io::Result<Value> {
    match name {
        PROCESS_LOG if !matches!(args["stream"].as_str(), Some("stdout" | "stderr")) => {
            return Err(invalid_input(
                "process_log requires stream stdout or stderr",
            ));
        }
        AGENT_REPLY => {
            let fields = args
                .as_object_mut()
                .ok_or_else(|| invalid_input("expected arguments object"))?;
            if fields.contains_key("stream") {
                return Err(invalid_input("agent_reply does not take stream"));
            }
            fields.insert("stream".into(), json!("reply"));
        }
        _ => {}
    }
    if matches!(name, PROCESS_LOG | AGENT_REPLY)
        && let Some(fields) = args.as_object_mut()
    {
        fields.entry("bytes").or_insert(json!(DEFAULT_READ_BYTES));
    }
    Ok(args)
}

#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
enum Stream {
    Stdout,
    Stderr,
    Reply,
}

impl Stream {
    fn name(&self) -> &'static str {
        match self {
            Self::Stdout => "stdout",
            Self::Stderr => "stderr",
            Self::Reply => "reply",
        }
    }
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Mode {
    #[default]
    Read,
    Tail,
    Search,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    attempt_id: i64,
    stream: Stream,
    #[serde(default)]
    mode: Mode,
    #[serde(default)]
    cursor: u64,
    bytes: Option<usize>,
    lines: Option<usize>,
    query: Option<String>,
    max_matches: Option<usize>,
    context_bytes: Option<usize>,
}

type BytePage = (Vec<u8>, u64, bool);

struct Page {
    bytes: Vec<u8>,
    total_bytes: u64,
    complete: bool,
    live: bool,
}

impl Page {
    fn new((bytes, total_bytes, complete): BytePage, live: bool) -> Self {
        Self {
            bytes,
            total_bytes,
            complete,
            live,
        }
    }

    fn can_grow(&self) -> bool {
        self.live && !self.complete
    }

    fn next_cursor(&self, end: u64) -> Option<u64> {
        (end < self.total_bytes || self.can_grow()).then_some(end)
    }

    fn text_end(&self, offset: u64) -> usize {
        // Keep a partial UTF-8 sequence for the next read. A finished (even
        // if truncated) stream instead renders its final incomplete bytes lossily.
        let mut remaining = self.bytes.as_slice();
        if self.next_cursor(offset + remaining.len() as u64).is_some() {
            while let Err(error) = std::str::from_utf8(remaining) {
                match error.error_len() {
                    Some(bytes) => remaining = &remaining[error.valid_up_to() + bytes..],
                    None => return self.bytes.len() - remaining.len() + error.valid_up_to(),
                }
            }
        }
        self.bytes.len()
    }
}

/// `live` is scoped to the current dispatcher/session. Return `None` to look
/// up the retained stream, or a page with an empty byte vector at/past live EOF.
/// A zero limit requests metadata only. The tuple is (bytes, total bytes, complete).
pub(crate) fn read_diagnostic(
    scope: &ExternalActions,
    args: Value,
    mut live: impl FnMut(i64, &str, u64, usize) -> io::Result<Option<BytePage>>,
) -> Result<Value, Box<dyn Error>> {
    let request: Request = serde_json::from_value(args)?;
    let attempt = request.attempt_id;
    let stream = request.stream.name();
    diagnostic_result(request, |offset, limit| {
        if let Some(page) = live(attempt, stream, offset, limit)? {
            return Ok(Page::new(page, true));
        }
        let page = scope
            .diagnostic_page(attempt, stream, offset, limit)?
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::NotFound,
                    "diagnostic unavailable in this session (missing or expired)",
                )
            })?;
        Ok(Page::new(page, false))
    })
}

fn diagnostic_result(
    request: Request,
    mut load: impl FnMut(u64, usize) -> Result<Page, Box<dyn Error>>,
) -> Result<Value, Box<dyn Error>> {
    let mut load = |offset, limit| -> Result<Page, Box<dyn Error>> {
        let page = load(offset, limit)?;
        let expected = page.total_bytes.saturating_sub(offset).min(limit as u64);
        if page.bytes.len() as u64 != expected {
            return Err(
                io::Error::new(io::ErrorKind::InvalidData, "invalid diagnostic page").into(),
            );
        }
        Ok(page)
    };
    let cursor = request.cursor;
    let (page, mut result) = match request.mode {
        Mode::Read => {
            let bytes = bounded(request.bytes, OUTPUT_LIMIT, 4, OUTPUT_LIMIT, "bytes")?;
            let page = load(cursor, bytes)?;
            let end = page.text_end(cursor);
            let result = json!({
                "cursor": cursor, "next_cursor": page.next_cursor(cursor + end as u64),
                "text": String::from_utf8_lossy(&page.bytes[..end]),
            });
            (page, result)
        }
        Mode::Tail => {
            let lines = bounded(request.lines, DEFAULT_LINES, 1, MAX_LINES, "lines")?;
            tail(lines, load)?
        }
        Mode::Search => {
            let query = request.query.as_deref().unwrap_or_default().as_bytes();
            if query.is_empty() || query.len() > MAX_QUERY_BYTES {
                return Err(invalid_input("search query must contain 1 to 256 UTF-8 bytes").into());
            }
            let max_matches = bounded(
                request.max_matches,
                DEFAULT_MATCHES,
                1,
                MAX_MATCHES,
                "max_matches",
            )?;
            let context = bounded(
                request.context_bytes,
                DEFAULT_CONTEXT_BYTES,
                0,
                MAX_CONTEXT_BYTES,
                "context_bytes",
            )?;
            search(cursor, query, max_matches, context, load)?
        }
    };
    result["attempt_id"] = json!(request.attempt_id);
    result["stream"] = json!(request.stream.name());
    result["total_bytes"] = json!(page.total_bytes);
    result["complete"] = json!(page.complete);
    result["live"] = json!(page.live);
    Ok(result)
}

fn invalid_input(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message.into())
}

fn bounded(
    value: Option<usize>,
    default: usize,
    min: usize,
    max: usize,
    name: &str,
) -> io::Result<usize> {
    let value = value.unwrap_or(default);
    if !(min..=max).contains(&value) {
        return Err(invalid_input(format!(
            "{name} must be between {min} and {max}"
        )));
    }
    Ok(value)
}

fn tail(
    lines: usize,
    mut load: impl FnMut(u64, usize) -> Result<Page, Box<dyn Error>>,
) -> Result<(Page, Value), Box<dyn Error>> {
    let snapshot_end = load(0, 0)?.total_bytes;
    let start = snapshot_end.saturating_sub(TAIL_BYTES as u64);
    // Read one extra byte when possible to detect a clipped first line. Pin
    // the end to this snapshot even if the stream grows during the next read.
    let base = start.saturating_sub(1);
    let page = load(base, (snapshot_end - base) as usize)?;
    let end = page.text_end(base);
    let floor = ((start - base) as usize).min(end);
    let bytes = &page.bytes[..end];
    // A final newline terminates a line; it does not add an empty line.
    let without_final_newline = bytes.strip_suffix(b"\n").unwrap_or(bytes);
    let from = without_final_newline
        .iter()
        .enumerate()
        .rev()
        .filter(|(_, byte)| **byte == b'\n')
        .nth(lines - 1)
        .map(|(offset, _)| offset + 1);
    let truncated = from.is_none() && floor > 0;
    let from = from.unwrap_or(floor);
    let result = json!({
        "mode": "tail", "cursor": base + from as u64,
        "next_cursor": page.next_cursor(base + end as u64),
        "text": String::from_utf8_lossy(&page.bytes[from..end]), "truncated": truncated,
    });
    Ok((page, result))
}

fn search(
    cursor: u64,
    query: &[u8],
    max_matches: usize,
    context: usize,
    mut load: impl FnMut(u64, usize) -> Result<Page, Box<dyn Error>>,
) -> Result<(Page, Value), Box<dyn Error>> {
    let start = cursor.saturating_sub(context as u64);
    let page = load(start, SEARCH_BYTES)?;
    if cursor > page.total_bytes && !page.live {
        return Err(invalid_input("diagnostic cursor past end of stream").into());
    }
    let bytes = &page.bytes;
    let first = (cursor - start) as usize;
    let candidates = bytes.len().saturating_sub(query.len() - 1);
    // A single bounded contiguous page can include multiple storage chunks.
    // Resume from the earliest possible untested start at the scan boundary,
    // including a partial query that might finish when live output grows.
    let mut next = first.max(candidates);
    let mut matches = Vec::new();
    let finder = memchr::memmem::Finder::new(query);
    let mut from = first;
    while let Some(relative) = bytes.get(from..).and_then(|rest| finder.find(rest)) {
        let index = from + relative;
        from = index + 1; // Keep overlapping matches.
        let end = index + query.len();
        let snippet_start = index.saturating_sub(context);
        let snippet_end = (end + context).min(bytes.len());
        matches.push(json!({
            "start_byte": start + index as u64, "end_byte": start + end as u64,
            "snippet_start_byte": start + snippet_start as u64,
            "snippet_end_byte": start + snippet_end as u64,
            "snippet": String::from_utf8_lossy(&bytes[snippet_start..snippet_end]),
        }));
        if matches.len() == max_matches {
            next = index + 1; // Include overlapping matches on the next page.
            break;
        }
    }
    let status = if next < candidates {
        "match_limit"
    } else if start + (bytes.len() as u64) < page.total_bytes {
        "scan_limit"
    } else {
        "exhausted"
    };
    let next_cursor = (status != "exhausted" || page.can_grow()).then_some(start + next as u64);
    let result = json!({
        "mode": "search", "cursor": cursor, "next_cursor": next_cursor,
        "matches": matches, "scanned_bytes": bytes.len(), "scan_status": status,
    });
    Ok((page, result))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(
        mut args: Value,
        bytes: &[u8],
        live: bool,
        complete: bool,
    ) -> Result<Value, Box<dyn Error>> {
        args["attempt_id"] = json!(2);
        args["stream"] = json!("stdout");
        diagnostic_result(serde_json::from_value(args)?, |offset, limit| {
            let offset = offset.min(bytes.len() as u64) as usize;
            let end = (offset + limit).min(bytes.len());
            Ok(Page::new(
                (bytes[offset..end].to_vec(), bytes.len() as u64, complete),
                live,
            ))
        })
    }

    #[test]
    fn names_select_streams_and_keep_the_legacy_page_size() {
        let command = output_args(PROCESS_LOG, json!({"stream":"stdout"})).unwrap();
        assert_eq!(command["bytes"], DEFAULT_READ_BYTES);
        assert!(output_args(PROCESS_LOG, json!({"stream":"reply"})).is_err());
        assert_eq!(
            output_args(AGENT_REPLY, json!({})).unwrap()["stream"],
            "reply"
        );
        assert!(output_args(AGENT_REPLY, json!({"stream":"stderr"})).is_err());
        assert!(
            output_args(LEGACY_OUTPUT, json!({"stream":"reply"}))
                .unwrap()
                .get("bytes")
                .is_none()
        );
        let page = run(json!({"bytes":4}), "abc🦊".as_bytes(), false, true).unwrap();
        assert_eq!(page["text"], "abc");
        assert_eq!(page["next_cursor"], 3);
        assert!(run(json!({"bytes":OUTPUT_LIMIT + 1}), b"a", false, true).is_err());
    }

    #[test]
    fn default_read_preserves_byte_cursors_at_utf8_page_boundary() {
        let mut bytes = vec![b'a'; OUTPUT_LIMIT - 1];
        bytes.extend_from_slice("🦊".as_bytes());
        bytes.push(0xff);
        let first = run(json!({}), &bytes, false, true).unwrap();
        assert_eq!(first["next_cursor"], OUTPUT_LIMIT - 1);
        assert_eq!(first["text"].as_str().unwrap().len(), OUTPUT_LIMIT - 1);
        let final_page = run(json!({"cursor": first["next_cursor"]}), &bytes, false, true).unwrap();
        assert_eq!(final_page["text"], "🦊�");
        assert_eq!(final_page["next_cursor"], Value::Null);
    }

    #[test]
    fn live_read_waits_at_or_past_eof_and_can_finish_partial_utf8() {
        for cursor in [3, 10, u64::MAX] {
            let end = run(json!({"cursor": cursor}), b"abc", true, false).unwrap();
            assert_eq!(end["text"], "");
            assert_eq!(end["next_cursor"], cursor);
            assert_eq!(end["live"], true);
        }
        let partial = run(json!({}), b"abc\xf0\x9f", true, false).unwrap();
        assert_eq!(partial["text"], "abc");
        assert_eq!(partial["next_cursor"], 3);
        let finished = run(
            json!({"cursor": partial["next_cursor"]}),
            "abc🦊".as_bytes(),
            false,
            true,
        )
        .unwrap();
        assert_eq!(finished["text"], "🦊");
        assert_eq!(finished["next_cursor"], Value::Null);
        let truncated = run(json!({}), b"abc\xf0\x9f", false, false).unwrap();
        assert_eq!(truncated["text"], "abc�");
        assert_eq!(truncated["next_cursor"], Value::Null);
        assert_eq!(truncated["live"], false);
    }

    #[test]
    fn tail_counts_terminated_and_unterminated_lines() {
        for bytes in [b"a\nb\nc".as_slice(), b"a\nb\nc\n"] {
            let result = run(json!({"mode":"tail","lines":2}), bytes, true, false).unwrap();
            assert_eq!(result["text"], std::str::from_utf8(&bytes[2..]).unwrap());
            assert_eq!(result["cursor"], 2);
            assert_eq!(result["next_cursor"], bytes.len());
            assert_eq!(result["truncated"], false);
        }
        let empty = run(json!({"mode":"tail"}), b"", false, true).unwrap();
        assert_eq!(empty["text"], "");
        assert_eq!(empty["next_cursor"], Value::Null);
    }

    #[test]
    fn tail_caps_bytes_and_detects_an_exact_line_boundary() {
        let mut bytes = vec![b'a'; TAIL_BYTES + 1];
        let one_line = json!({"mode":"tail","lines":1});
        let clipped = run(one_line.clone(), &bytes, false, true).unwrap();
        assert_eq!(clipped["text"].as_str().unwrap().len(), TAIL_BYTES);
        assert_eq!(clipped["cursor"], 1);
        assert_eq!(clipped["truncated"], true);
        bytes[0] = b'\n';
        let whole = run(one_line, &bytes, false, true).unwrap();
        assert_eq!(whole["text"].as_str().unwrap().len(), TAIL_BYTES);
        assert_eq!(whole["truncated"], false);
        let missing_line = run(json!({"mode":"tail","lines":2}), &bytes, false, true).unwrap();
        assert_eq!(missing_line["truncated"], true);
    }

    #[test]
    fn search_finds_literal_matches_straddling_scan_boundary() {
        let mut bytes = vec![b'a'; SEARCH_BYTES - 2];
        bytes.extend_from_slice("β.* [tail]".as_bytes());
        let first = run(
            json!({"mode":"search","query":"β.*","context_bytes":2}),
            &bytes,
            false,
            true,
        )
        .unwrap();
        assert_eq!(first["scan_status"], "scan_limit");
        assert_eq!(first["scanned_bytes"], SEARCH_BYTES);
        assert_eq!(first["matches"], json!([]));
        let second = run(
            json!({"mode":"search","query":"β.*","context_bytes":2,"cursor":first["next_cursor"]}),
            &bytes,
            false,
            true,
        )
        .unwrap();
        assert_eq!(second["scan_status"], "exhausted");
        assert_eq!(second["next_cursor"], Value::Null);
        assert_eq!(
            second["matches"],
            json!([{
                "start_byte":SEARCH_BYTES - 2, "end_byte":SEARCH_BYTES + 2,
                "snippet_start_byte":SEARCH_BYTES - 4, "snippet_end_byte":SEARCH_BYTES + 4,
                "snippet":"aaβ.* ["
            }])
        );
    }

    #[test]
    fn search_resumes_after_match_cap_including_overlapping_matches() {
        let mut args = json!({"mode":"search","query":"aba","max_matches":1,"context_bytes":0});
        let first = run(args.clone(), b"ababa", false, true).unwrap();
        assert_eq!(first["scan_status"], "match_limit");
        assert_eq!(first["matches"][0]["start_byte"], 0);
        args["cursor"] = first["next_cursor"].clone();
        let second = run(args, b"ababa", false, true).unwrap();
        assert_eq!(second["scan_status"], "exhausted");
        assert_eq!(second["matches"][0]["start_byte"], 2);
        assert_eq!(second["next_cursor"], Value::Null);
    }

    #[test]
    fn search_live_eof_preserves_partial_match_and_future_cursor() {
        let mut args = json!({"mode":"search","query":"xyz"});
        let first = run(args.clone(), b"abcxy", true, false).unwrap();
        assert_eq!(first["scan_status"], "exhausted");
        assert_eq!(first["next_cursor"], 3);
        args["cursor"] = first["next_cursor"].clone();
        let resumed = run(args.clone(), b"abcxyz", false, false).unwrap();
        assert_eq!(resumed["matches"][0]["start_byte"], 3);
        assert_eq!(resumed["next_cursor"], Value::Null);
        args["cursor"] = json!(u64::MAX);
        let future = run(args, b"abc", true, false).unwrap();
        assert_eq!(future["next_cursor"], u64::MAX);
    }

    #[test]
    fn rejects_search_and_tail_requests_outside_limits() {
        for request in [
            json!({"mode":"tail","lines":0}),
            json!({"mode":"tail","lines":MAX_LINES + 1}),
            json!({"mode":"search"}),
            json!({"mode":"search","query":"猫".repeat(MAX_QUERY_BYTES / 3 + 1)}),
            json!({"mode":"search","query":"a","max_matches":MAX_MATCHES + 1}),
            json!({"mode":"search","query":"a","context_bytes":MAX_CONTEXT_BYTES + 1}),
        ] {
            let error = run(request, b"abc", false, true).unwrap_err();
            assert_eq!(
                error.downcast::<io::Error>().unwrap().kind(),
                io::ErrorKind::InvalidInput
            );
        }
    }
}
