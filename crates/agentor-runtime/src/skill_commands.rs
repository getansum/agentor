//! Explicit user commands; ordinary prompt and tool text is never interpreted here.
use crate::{RuntimeError, SessionCommand};
use serde_json::Value;

pub fn parse_skill_command(text: &str) -> Option<Result<SessionCommand, RuntimeError>> {
    let text = text.trim();
    let (command, tail) = text.split_once(char::is_whitespace).unwrap_or((text, ""));
    if command != "/skill" {
        return None;
    }
    let tail = tail.trim_start();
    let (id, arguments) = tail.split_once(char::is_whitespace).unwrap_or((tail, ""));
    Some(if id.is_empty() {
        Err(RuntimeError::Skill("use /skill <id> [arguments]".into()))
    } else {
        Ok(SessionCommand::UseSkill {
            id: id.into(),
            arguments: arguments.trim_start().into(),
        })
    })
}

pub fn format_skill_list(catalog: &Value) -> String {
    let mut text = String::from("Available skills · /skill <id> [arguments]");
    if let Some(entries) = catalog["metadata"].as_array() {
        for entry in entries {
            if let Some(id) = entry["id"].as_str() {
                text.push_str("\n• ");
                text.push_str(id);
                if let Some(description) = entry["description"].as_str().filter(|s| !s.is_empty()) {
                    text.push_str(" — ");
                    text.push_str(description);
                }
            }
        }
        if entries.is_empty() {
            text.push_str("\nNo skills available for manual invocation.");
        }
    }
    text
}
