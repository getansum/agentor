//! Deterministic extraction from an individual completed message.
use agentor_memory::MemorySource;

pub(crate) struct Candidate {
    pub id: String,
    pub text: String,
    pub reference: String,
}

pub(crate) fn opted_out(content: &str) -> bool {
    let lower = content.to_lowercase();
    [
        "не запоминай",
        "не сохраняй",
        "do not remember",
        "don't remember",
        "do not save",
        "don't save",
    ]
    .iter()
    .any(|phrase| lower.contains(phrase))
}

/// Only a result paired with the question tool is a human answer.
pub(crate) fn answer_opted_out(messages: &[agentor_model::Message]) -> bool {
    use crate::journal::{AnswerValue, SavedAnswer};
    use agentor_model::Message;

    let mut questions = std::collections::HashSet::new();
    for message in messages {
        match message {
            Message::Assistant(reply) => questions.extend(
                reply
                    .tool_calls
                    .iter()
                    .filter(|call| call.name == "question")
                    .map(|call| call.id.as_str()),
            ),
            Message::Tool(result) if questions.remove(result.tool_call_id.as_str()) => {
                if let Ok(SavedAnswer::Answered(AnswerValue::Text { text })) =
                    serde_json::from_str(&result.content)
                    && opted_out(&text)
                {
                    return true;
                }
            }
            _ => {}
        }
    }
    false
}

pub(crate) fn candidates(content: &str, source: MemorySource, message: usize) -> Vec<Candidate> {
    if content.len() > 32 * 1024 {
        return Vec::new();
    }
    let prefixes: &[(&str, &str)] = match source {
        MemorySource::User => &[
            ("Project decision ", "decision"),
            ("Решение проекта ", "decision"),
            ("Project preference ", "preference"),
            ("Предпочтение проекта ", "preference"),
        ],
        MemorySource::Hypothesis => &[
            ("Project decision:", "hypothesis"),
            ("Решение проекта:", "hypothesis"),
        ],
        MemorySource::Code => return Vec::new(),
    };
    let mut fence = None;
    let mut found = Vec::<Candidate>::new();
    for (index, line) in content.lines().enumerate() {
        let trimmed = line.trim_start();
        if let Some((delimiter, width)) = fence {
            let count = trimmed.chars().take_while(|c| *c == delimiter).count();
            if count >= width && trimmed[count..].trim().is_empty() {
                fence = None;
            }
            continue;
        }
        if let Some(delimiter @ ('`' | '~')) = trimmed.chars().next() {
            let width = trimmed.chars().take_while(|c| *c == delimiter).count();
            if width >= 3 {
                fence = Some((delimiter, width));
                continue;
            }
        }
        let Some((raw, kind)) = prefixes
            .iter()
            .find_map(|(prefix, kind)| line.strip_prefix(prefix).map(|raw| (raw, *kind)))
        else {
            continue;
        };
        let (id, text) = if source == MemorySource::User {
            let Some((topic, text)) = raw.split_once(':') else {
                continue;
            };
            let topic = topic.trim();
            if topic.is_empty()
                || topic.len() > 64
                || !topic
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
            {
                continue;
            }
            (
                format!("user-{kind}-{}", topic.to_ascii_lowercase()),
                text.trim(),
            )
        } else {
            let text = raw.trim();
            (
                format!("decision-{}", blake3::hash(text.as_bytes()).to_hex()),
                text,
            )
        };
        if !safe(text) {
            continue;
        }
        let candidate = Candidate {
            id,
            text: text.to_owned(),
            reference: format!(
                "{} {kind}, message {message}, line {}",
                source.as_str(),
                index + 1
            ),
        };
        if let Some(previous) = found
            .iter_mut()
            .find(|previous| previous.id == candidate.id)
        {
            *previous = candidate;
        } else if found.len() < 8 {
            found.push(candidate);
        }
    }
    found
}

fn safe(text: &str) -> bool {
    let lower = text.to_lowercase();
    !text.is_empty()
        && text.len() <= 512
        && !text.chars().any(char::is_control)
        && ![
            "secret",
            "token",
            "password",
            "пароль",
            "секрет",
            "bearer ",
            "private key",
            "api_key",
            "api key",
            "sk-",
            "://",
            "ghp_",
            "github_pat_",
            "akia",
            "-----begin",
        ]
        .iter()
        .any(|needle| lower.contains(needle))
        && !text
            .split(|c: char| {
                !c.is_ascii_alphanumeric() && !matches!(c, '_' | '-' | '+' | '/' | '=')
            })
            .any(|word| word.len() >= 24 && word.bytes().any(|b| b.is_ascii_digit()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use agentor_model::{AssistantMessage, Message, ToolCall, ToolResult};

    #[test]
    fn only_a_paired_human_answer_can_suppress_capture() {
        let exchange = |name: &str, result_id: &str| {
            [
                Message::Assistant(AssistantMessage {
                    content: None,
                    tool_calls: vec![ToolCall {
                        id: "q".into(),
                        name: name.into(),
                        arguments: Default::default(),
                    }],
                }),
                Message::Tool(ToolResult {
                    tool_call_id: result_id.into(),
                    content: r#"{"status":"answered","text":"не сохраняй"}"#.into(),
                }),
            ]
        };
        assert!(answer_opted_out(&exchange("question", "q")));
        assert!(!answer_opted_out(&exchange("read", "q")));
        assert!(!answer_opted_out(&exchange("question", "unrelated")));
    }
}
