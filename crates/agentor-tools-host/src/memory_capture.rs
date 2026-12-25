//! Deterministic extraction from an individual completed message.
use agentor_memory::MemorySource;
use std::borrow::Cow;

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

/// Text with user authority only. A tool result must match the question call in
/// its own assistant batch; other results, model replies and files are not input.
pub(crate) fn user_text(
    messages: &[agentor_model::Message],
) -> impl Iterator<Item = (usize, Cow<'_, str>)> {
    use agentor_model::Message;
    use agentor_session_store::{AnswerValue, SavedAnswer};

    let mut questions = std::collections::HashMap::new();
    messages
        .iter()
        .enumerate()
        .filter_map(move |(index, message)| {
            let text = match message {
                Message::User { content }
                | Message::UserMedia { content, .. }
                | Message::Steering { content, .. } => {
                    questions.clear();
                    Cow::Borrowed(content.as_str())
                }
                Message::Assistant(reply) => {
                    questions.clear();
                    questions.extend(
                        reply
                            .tool_calls
                            .iter()
                            .filter(|call| call.name == "question")
                            .map(|call| (call.id.as_str(), &call.arguments)),
                    );
                    return None;
                }
                Message::Tool(result) => {
                    let arguments = questions.remove(result.tool_call_id.as_str())?;
                    match serde_json::from_str(&result.content).ok()? {
                        SavedAnswer::Answered(AnswerValue::Text { text }) => Cow::Owned(text),
                        SavedAnswer::Answered(AnswerValue::Selected { selected }) => {
                            // Selected labels may veto capture, but their model-authored
                            // text must not be persisted as a user decision.
                            let options = arguments.get("options")?.as_array()?;
                            let veto = options.iter().any(|option| {
                                option["id"]
                                    .as_str()
                                    .is_some_and(|id| selected.iter().any(|choice| choice == id))
                                    && option["label"].as_str().is_some_and(opted_out)
                            });
                            if !veto {
                                return None;
                            }
                            Cow::Borrowed("do not remember")
                        }
                        _ => return None,
                    }
                }
                _ => return None,
            };
            Some((index, text))
        })
}

pub(crate) fn candidates(content: &str, source: MemorySource, message: usize) -> Vec<Candidate> {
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
    // Fold by identity before writing: later decisions must win even when
    // their first occurrence was far into the source message.
    let mut found = std::collections::BTreeMap::new();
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
                skip_candidate(source, message, index + 1, "missing_topic_separator");
                continue;
            };
            let topic = topic.trim();
            if topic.is_empty()
                || topic.len() > 64
                || !topic
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
            {
                skip_candidate(source, message, index + 1, "invalid_topic");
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
            skip_candidate(source, message, index + 1, "observation_policy");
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
        found.insert(candidate.id.clone(), candidate);
    }
    found.into_values().collect()
}

fn skip_candidate(source: MemorySource, message: usize, line: usize, reason: &'static str) {
    agentor_diagnostics::info!(
        event = "memory_capture_skipped",
        reason,
        source = source.as_str(),
        message,
        line
    );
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
    fn long_unicode_input_preserves_all_explicit_decisions_and_latest_correction() {
        let mut text = format!(
            "```\n{}\nProject decision ignored: quoted text\n```\n",
            "Юникод\\\"\n".repeat(5000)
        );
        for n in 0..12 {
            use std::fmt::Write as _;
            writeln!(text, "Project decision topic-{n}: first choice").unwrap();
        }
        text.push_str("Project decision topic-0: revised choice\n");
        let found = candidates(&text, MemorySource::User, 1);
        assert_eq!(found.len(), 12);
        assert!(
            found
                .iter()
                .any(|c| c.id == "user-decision-topic-0" && c.text == "revised choice")
        );
        assert!(found.iter().all(|c| c.id != "user-decision-ignored"));
    }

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
                    continuation: None,
                }),
                Message::Tool(ToolResult {
                    images: vec![],
                    tool_call_id: result_id.into(),
                    content: r#"{"status":"answered","text":"не сохраняй"}"#.into(),
                }),
            ]
        };
        let veto = |messages: &[Message]| user_text(messages).any(|(_, text)| opted_out(&text));
        assert!(veto(&exchange("question", "q")));
        assert!(!veto(&exchange("read", "q")));
        assert!(!veto(&exchange("question", "unrelated")));
        let mut selection = exchange("question", "q");
        let Message::Assistant(reply) = &mut selection[0] else {
            return;
        };
        reply.tool_calls[0].arguments.insert(
            "options".into(),
            serde_json::json!([
                {"id":"save","label":"Save"}, {"id":"skip","label":"Do not save"}
            ]),
        );
        let Message::Tool(result) = &mut selection[1] else {
            return;
        };
        result.content = r#"{"status":"answered","selected":["skip"]}"#.into();
        assert!(veto(&selection));
        let Message::Tool(result) = &mut selection[1] else {
            return;
        };
        result.content = r#"{"status":"answered","selected":["save"]}"#.into();
        assert!(!veto(&selection));
    }
}
