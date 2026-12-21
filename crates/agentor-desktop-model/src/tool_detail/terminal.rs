use crate::activity::ToolDetail;
use serde_json::Value;
pub struct Terminal {
    pub command: Option<String>,
    pub stdout: String,
    pub stderr: String,
    pub status: String,
    pub failed: bool,
}
fn word(s: &str) -> String {
    if !s.is_empty()
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_./-+:,@%".contains(&b))
    {
        s.into()
    } else {
        format!("'{}'", s.replace('\'', "'\\''"))
    }
}
fn command(tool: &ToolDetail) -> Option<String> {
    let args: Value = serde_json::from_str(&tool.arguments).ok()?;
    match tool.name.as_str() {
        "shell" => Some(args["script"].as_str()?.into()),
        "exec" => {
            let mut line = word(args["program"].as_str()?);
            for arg in args["args"].as_array().into_iter().flatten() {
                line.push(' ');
                line.push_str(&word(arg.as_str()?));
            }
            Some(line)
        }
        _ => None,
    }
}
fn stream(value: &Value, live: &str, progress: &Value) -> String {
    let fallback = if live.is_empty() {
        progress.as_str().unwrap_or_default()
    } else {
        live
    };
    let Some(text) = value.as_str().or_else(|| value["text"].as_str()) else {
        return fallback.into();
    };
    if value["truncated"] != true {
        return text.into();
    }
    let tail = value["tail"].as_str().unwrap_or(fallback);
    if tail.is_empty() || text.ends_with(tail) {
        format!("{text}\n…")
    } else if tail.starts_with(text) {
        tail.into()
    } else {
        format!("{text}\n…\n{tail}")
    }
}
pub fn project(tool: &ToolDetail, live: Option<[&str; 2]>, running: bool) -> Terminal {
    let raw = tool.result.as_deref().unwrap_or_default();
    let data: Value = serde_json::from_str(raw).unwrap_or_default();
    let [out, err] = live.unwrap_or_default();
    let progress = &data["progress"];
    let mut stdout = stream(
        data.get("terminal").unwrap_or(&data["stdout"]),
        out,
        &progress["stdout_tail"],
    );
    let mut stderr = stream(&data["stderr"], err, &progress["stderr_tail"]);
    let log = if let Some(rows) = data["matches"].as_array() {
        if rows.is_empty() {
            "No matches".into()
        } else {
            rows.iter()
                .filter_map(|r| r["snippet"].as_str())
                .collect::<Vec<_>>()
                .join("\n…\n")
        }
    } else if data.is_null() && !raw.trim().starts_with(['{', '[']) {
        raw.into()
    } else {
        stream(&data, "", &Value::Null)
    };
    if !log.is_empty() {
        if data["stream"] == "stderr" {
            stderr = log
        } else {
            stdout = log
        }
    }
    let exit = data["exit_code"].as_i64().filter(|&n| n != 0);
    let error = data["error"]
        .as_str()
        .or_else(|| data["error"]["message"].as_str());
    let state = data["status"].as_str().unwrap_or_default();
    let failed = error.is_some()
        || exit.is_some()
        || data["success"] == false
        || matches!(state, "failed" | "timed_out" | "cancelled" | "interrupted");
    let label = match state {
        "timed_out" => "Timed out",
        "cancelled" => "Cancelled",
        "interrupted" => "Interrupted",
        _ if failed => "Failed",
        "running" => "Running…",
        "queued" => "Queued",
        "cancelling" => "Stopping…",
        "sent" => "Input sent",
        "resized" => "Terminal resized",
        _ if data["requested"] == true => "Stop requested",
        _ if data["requested"] == false => "Stop not requested",
        _ if running => "Running…",
        _ if data.is_null() && !raw.is_empty() && stdout.is_empty() => "Incomplete output",
        _ if stdout.is_empty() && stderr.is_empty() => "No output",
        _ => "",
    };
    let mut status = error.unwrap_or(label).to_owned();
    if let Some(code) = exit {
        status.push_str(&format!(" · Exit code {code}"));
    }
    Terminal {
        command: command(tool),
        stdout,
        stderr,
        status,
        failed,
    }
}
#[cfg(test)]
mod tests {
    use super::super::output::fixture;
    use super::*;
    #[test]
    fn shell_does_not_repeat_live_output() {
        let t = fixture(
            "shell",
            r#"{"script":"cargo test"}"#,
            r#"{"stdout":{"text":"abc"},"exit_code":0}"#,
        );
        let v = project(&t, Some(["ab", ""]), false);
        assert_eq!(v.stdout, "abc");
        assert!(v.status.is_empty());
    }
    #[test]
    fn exec_quotes_and_errors() {
        let t = fixture(
            "exec",
            r#"{"program":"echo","args":["two words","$"]}"#,
            r#"{"exit_code":2}"#,
        );
        let v = project(&t, None, false);
        assert_eq!(v.command.unwrap(), "echo 'two words' '$'");
        assert!(v.failed && v.status.contains('2'));
    }
}
