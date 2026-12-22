use std::{collections::HashSet, error::Error, fmt};

use serde::{Deserialize, Serialize};

/// A question ID serialized as an unsigned 64-bit integer.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct QuestionId(pub u64);

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuestionOption {
    pub id: String,
    pub label: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Question {
    pub id: QuestionId,
    pub text: String,
    pub options: Vec<QuestionOption>,
    pub multiple: bool,
}

/// An answer with a `status` of `text`, `selected`, or `skipped`.
/// Text and selected option IDs are stored in `value`; `skipped` has no value.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", content = "value", rename_all = "snake_case")]
pub enum QuestionAnswer {
    Text(String),
    Selected(Vec<String>),
    Skipped,
}

/// A reply to a single question. Validate it with [`Question::validate_answer`]
/// before applying it to a question.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AnswerQuestion {
    pub question_id: QuestionId,
    pub answer: QuestionAnswer,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum InvalidAnswer {
    WrongQuestion,
    Empty,
    TooManyOptions,
    UnknownOption(String),
    DuplicateOption(String),
}

impl fmt::Display for InvalidAnswer {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::WrongQuestion => formatter.write_str("answer is for a different question"),
            Self::Empty => formatter.write_str("answer is empty"),
            Self::TooManyOptions => formatter.write_str("select only one option"),
            Self::UnknownOption(id) => write!(formatter, "unknown option: {id:?}"),
            Self::DuplicateOption(id) => write!(formatter, "option selected twice: {id:?}"),
        }
    }
}

impl Error for InvalidAnswer {}

/// A console answer could not be parsed. Validation failures keep their
/// [`InvalidAnswer`] reason.
#[derive(Debug, PartialEq, Eq)]
pub enum ParseAnswerError {
    OptionNumberOutOfRange,
    InvalidAnswer(InvalidAnswer),
}

impl fmt::Display for ParseAnswerError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::OptionNumberOutOfRange => formatter.write_str("No option with that number"),
            Self::InvalidAnswer(reason) => reason.fmt(formatter),
        }
    }
}

impl Error for ParseAnswerError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::OptionNumberOutOfRange => None,
            Self::InvalidAnswer(reason) => Some(reason),
        }
    }
}

impl From<InvalidAnswer> for ParseAnswerError {
    fn from(reason: InvalidAnswer) -> Self {
        Self::InvalidAnswer(reason)
    }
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

impl Question {
    pub fn validate_answer(&self, response: &AnswerQuestion) -> Result<(), InvalidAnswer> {
        if response.question_id != self.id {
            return Err(InvalidAnswer::WrongQuestion);
        }
        match &response.answer {
            QuestionAnswer::Text(text) if text.trim().is_empty() => Err(InvalidAnswer::Empty),
            QuestionAnswer::Text(_) | QuestionAnswer::Skipped => Ok(()),
            QuestionAnswer::Selected(ids) => self.validate_selection(ids),
        }
    }

    fn validate_selection(&self, ids: &[String]) -> Result<(), InvalidAnswer> {
        if ids.is_empty() {
            return Err(InvalidAnswer::Empty);
        }
        if !self.multiple && ids.len() > 1 {
            return Err(InvalidAnswer::TooManyOptions);
        }
        let mut seen = HashSet::with_capacity(ids.len());
        for id in ids {
            if !self.options.iter().any(|option| option.id == *id) {
                return Err(InvalidAnswer::UnknownOption(id.clone()));
            }
            if !seen.insert(id) {
                return Err(InvalidAnswer::DuplicateOption(id.clone()));
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    #[test]
    fn question_and_answers_round_trip() -> serde_json::Result<()> {
        let question = Question {
            id: QuestionId(u64::MAX),
            text: "Which formats?".into(),
            options: vec![
                QuestionOption {
                    id: "json".into(),
                    label: "JSON".into(),
                },
                QuestionOption {
                    id: "toml".into(),
                    label: "TOML".into(),
                },
            ],
            multiple: true,
        };
        let encoded = serde_json::to_string(&question)?;
        assert_eq!(
            serde_json::from_str::<Value>(&encoded)?,
            json!({
                "id": u64::MAX,
                "text": "Which formats?",
                "options": [{"id": "json", "label": "JSON"}, {"id": "toml", "label": "TOML"}],
                "multiple": true
            }),
        );
        let restored: Question = serde_json::from_str(&encoded)?;
        assert_eq!(restored, question);

        for (answer, expected) in [
            (
                QuestionAnswer::Text("Another format".into()),
                json!({"status": "text", "value": "Another format"}),
            ),
            (
                QuestionAnswer::Selected(vec!["toml".into(), "json".into()]),
                json!({"status": "selected", "value": ["toml", "json"]}),
            ),
            (QuestionAnswer::Skipped, json!({"status": "skipped"})),
        ] {
            let reply = AnswerQuestion {
                question_id: question.id,
                answer,
            };
            let encoded = serde_json::to_string(&reply)?;
            assert_eq!(
                serde_json::from_str::<Value>(&encoded)?,
                json!({"question_id": u64::MAX, "answer": expected}),
            );
            let decoded: AnswerQuestion = serde_json::from_str(&encoded)?;
            assert_eq!(decoded, reply);
            assert_eq!(restored.validate_answer(&decoded), Ok(()));
        }
        Ok(())
    }

    #[test]
    fn validates_selection_and_question_id() {
        let mut question = Question {
            id: QuestionId(7),
            text: "Which formats?".into(),
            options: ["json", "toml"]
                .map(|id| QuestionOption {
                    id: id.into(),
                    label: id.to_uppercase(),
                })
                .into(),
            multiple: true,
        };
        let mut reply = AnswerQuestion {
            question_id: QuestionId(8),
            answer: QuestionAnswer::Selected(vec!["json".into(), "toml".into()]),
        };
        assert_eq!(
            question.validate_answer(&reply),
            Err(InvalidAnswer::WrongQuestion)
        );
        reply.question_id = question.id;
        assert_eq!(question.validate_answer(&reply), Ok(()));
        question.multiple = false;
        assert_eq!(
            question.validate_answer(&reply),
            Err(InvalidAnswer::TooManyOptions)
        );
        reply.answer = QuestionAnswer::Selected(vec!["yaml".into()]);
        assert_eq!(
            question.validate_answer(&reply),
            Err(InvalidAnswer::UnknownOption("yaml".into()))
        );
        question.multiple = true;
        reply.answer = QuestionAnswer::Selected(vec!["json".into(), "json".into()]);
        assert_eq!(
            question.validate_answer(&reply),
            Err(InvalidAnswer::DuplicateOption("json".into()))
        );
        reply.answer = QuestionAnswer::Text("Another format".into());
        assert_eq!(question.validate_answer(&reply), Ok(()));
        reply.answer = QuestionAnswer::Text("  ".into());
        assert_eq!(question.validate_answer(&reply), Err(InvalidAnswer::Empty));
        reply.answer = QuestionAnswer::Skipped;
        assert_eq!(question.validate_answer(&reply), Ok(()));
    }

    fn option_question(multiple: bool) -> Question {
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
        let mut question = option_question(true);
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
        let single = option_question(false);
        let multiple = option_question(true);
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
