use std::{collections::HashSet, io};

use agentor_protocol::{
    AnswerQuestion, InvalidAnswer, Question, QuestionAnswer, QuestionId, QuestionOption,
};
use serde::Deserialize;
use serde_json::{Value, json};

use super::Tool;

pub(super) fn definition() -> Value {
    json!({"name":Tool::Question.name(), "description":"Ask the user for a decision needed to continue.", "parameters":{
        "type":"object", "required":["question"], "additionalProperties":false,
        "properties":{"question":{"type":"string","minLength":1}, "multiple":{"type":"boolean"},
            "options":{"type":"array","items":{"type":"object","required":["id","label"], "additionalProperties":false,
                "properties":{"id":{"type":"string","minLength":1},"label":{"type":"string","minLength":1}}}}}
    }})
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct QuestionArgs {
    question: String,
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

pub(super) fn parse(args: Value) -> io::Result<Question> {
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
    Ok(Question {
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
    })
}

#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum ParseAnswerError {
    #[error("No option with that number")]
    OptionNumberOutOfRange,
    #[error(transparent)]
    InvalidAnswer(#[from] InvalidAnswer),
}

/// Parses and validates an explicit answer using the console's answer syntax.
///
/// Trailing CR and LF characters are removed. Whitespace-only input skips the
/// question. If the question has options and every comma-separated part parses
/// as a `usize` after trimming, the input selects one-based option numbers in
/// the given order. All other input is preserved as free text.
pub fn parse_answer(question: &Question, input: &str) -> Result<QuestionAnswer, ParseAnswerError> {
    let response = AnswerQuestion {
        question_id: question.id,
        answer: parse_selection_or_text(question, input.trim_end_matches(['\r', '\n']))?,
    };
    question.validate_answer(&response)?;
    Ok(response.answer)
}

fn parse_selection_or_text(
    question: &Question,
    line: &str,
) -> Result<QuestionAnswer, ParseAnswerError> {
    if line.trim().is_empty() {
        return Ok(QuestionAnswer::Skipped);
    }
    if !question.options.is_empty() {
        let numbers = line
            .split(',')
            .map(|part| part.trim().parse::<usize>())
            .collect::<Result<Vec<_>, _>>();
        if let Ok(numbers) = numbers {
            let selected = numbers
                .into_iter()
                .map(|number| {
                    number
                        .checked_sub(1)
                        .and_then(|index| question.options.get(index))
                        .map(|option| option.id.clone())
                        .ok_or(ParseAnswerError::OptionNumberOutOfRange)
                })
                .collect::<Result<Vec<_>, _>>()?;
            return Ok(QuestionAnswer::Selected(selected));
        }
    }
    Ok(QuestionAnswer::Text(line.to_owned()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn question(multiple: bool) -> Question {
        Question {
            id: QuestionId(7),
            text: "Which formats?".into(),
            multiple,
            options: vec![
                QuestionOption {
                    id: "json".into(),
                    label: "JSON".into(),
                },
                QuestionOption {
                    id: "text".into(),
                    label: "Text".into(),
                },
            ],
        }
    }

    #[test]
    fn parses_console_answer_syntax() {
        let mut question = question(true);
        assert_eq!(
            parse_answer(&question, " \t\r\n"),
            Ok(QuestionAnswer::Skipped)
        );
        assert_eq!(
            parse_answer(&question, " +02, 1 \r\n"),
            Ok(QuestionAnswer::Selected(vec!["text".into(), "json".into()]))
        );
        for text in [" 3, text ", "1,", "0, -1", "JSON"] {
            assert_eq!(
                parse_answer(&question, &format!("{text}\r\n")),
                Ok(QuestionAnswer::Text(text.into()))
            );
        }
        let overflow = format!("{}0", usize::MAX);
        assert_eq!(
            parse_answer(&question, &overflow),
            Ok(QuestionAnswer::Text(overflow))
        );

        question.options.clear();
        assert_eq!(
            parse_answer(&question, " 2, 1 "),
            Ok(QuestionAnswer::Text(" 2, 1 ".into()))
        );
    }

    #[test]
    fn reports_number_and_validation_errors_with_console_diagnostics() {
        let single = question(false);
        let multiple = question(true);
        for (question, input, expected, message) in [
            (
                &single,
                "0, 1",
                ParseAnswerError::OptionNumberOutOfRange,
                "No option with that number",
            ),
            (
                &single,
                "1, 2",
                ParseAnswerError::InvalidAnswer(InvalidAnswer::TooManyOptions),
                "select only one option",
            ),
            (
                &multiple,
                "2, 2",
                ParseAnswerError::InvalidAnswer(InvalidAnswer::DuplicateOption("text".into())),
                "option selected twice: \"text\"",
            ),
        ] {
            let error = parse_answer(question, input).unwrap_err();
            assert_eq!(error, expected);
            assert_eq!(error.to_string(), message);
        }
    }
}
