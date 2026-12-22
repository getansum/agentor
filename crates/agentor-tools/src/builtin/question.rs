use std::{collections::HashSet, io};

use agentor_protocol::{Question, QuestionId, QuestionOption};
use serde::Deserialize;
use serde_json::{Value, json};

use super::Tool;

pub(super) fn definition() -> Value {
    json!({"name":Tool::Question.name(), "description":"Ask with question, options and optional multiple. Normally pauses. Set defer=true for optional input while continuing independent work. Withdraw an obsolete deferred question with withdraw_id alone. Never assume consent.", "parameters":{
        "type":"object", "additionalProperties":false,
        "properties":{"withdraw_id":{"type":"integer","minimum":1},"defer":{"type":"boolean"},"question":{"type":"string","minLength":1}, "multiple":{"type":"boolean"},
            "options":{"type":"array","items":{"type":"object","required":["id","label"], "additionalProperties":false,
                "properties":{"id":{"type":"string","minLength":1},"label":{"type":"string","minLength":1}}}}}
    }})
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct QuestionArgs {
    question: String,
    #[serde(default)]
    defer: bool,
    #[serde(default)]
    options: Vec<OptionArgs>,
    #[serde(default)]
    multiple: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct OptionArgs {
    id: String,
    label: String,
}

pub enum QuestionRequest {
    Ask(Question),
    Defer(Question),
    Withdraw(QuestionId),
}

pub(super) fn parse(args: Value) -> io::Result<QuestionRequest> {
    if let Some(id) = args.get("withdraw_id").and_then(Value::as_u64)
        && id > 0
        && args.as_object().is_some_and(|args| args.len() == 1)
    {
        return Ok(QuestionRequest::Withdraw(QuestionId(id)));
    }
    let args: QuestionArgs = super::decode(args)?;
    if args.question.trim().is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "question is empty",
        ));
    }
    let mut seen = HashSet::new();
    for option in &args.options {
        if option.id.trim().is_empty() || option.label.trim().is_empty() || !seen.insert(&option.id)
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid question options",
            ));
        }
    }
    let question = Question {
        id: QuestionId(0),
        text: args.question,
        multiple: args.multiple,
        options: args
            .options
            .into_iter()
            .map(|option| QuestionOption {
                id: option.id,
                label: option.label,
            })
            .collect(),
    };
    Ok(if args.defer {
        QuestionRequest::Defer(question)
    } else {
        QuestionRequest::Ask(question)
    })
}

pub use agentor_protocol::{ParseAnswerError, parse_answer};
