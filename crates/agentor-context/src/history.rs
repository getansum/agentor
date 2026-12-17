use std::{collections::HashSet, fmt};

use agentor_model::Message;

/// Неделимая группа сообщений в хронологическом порядке.
/// Принимает только завершённые вызовы инструментов с результатами в той же группе.
#[derive(Clone, Copy)]
pub struct HistoryGroup<'a> {
    messages: &'a [Message],
    input_tokens: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum HistoryGroupError {
    Empty,
    DuplicateToolCallId { index: usize },
    UnexpectedToolResult { index: usize },
    MissingToolResults { assistant_index: usize },
}

impl fmt::Display for HistoryGroupError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Empty => write!(formatter, "history group is empty"),
            Self::DuplicateToolCallId { index } => {
                write!(formatter, "duplicate tool call ID at message {index}")
            }
            Self::UnexpectedToolResult { index } => {
                write!(formatter, "unexpected tool result at message {index}")
            }
            Self::MissingToolResults { assistant_index } => {
                write!(
                    formatter,
                    "missing tool results for message {assistant_index}"
                )
            }
        }
    }
}

impl std::error::Error for HistoryGroupError {}

impl<'a> HistoryGroup<'a> {
    /// Каждый набор вызовов должен сразу сопровождаться одним результатом на ID.
    /// Результаты могут идти в любом порядке. Индексы в ошибках отсчитываются от нуля.
    /// Границы остальных смысловых групп и оценку токенов определяет вызывающий код.
    pub fn new(messages: &'a [Message], input_tokens: u64) -> Result<Self, HistoryGroupError> {
        if messages.is_empty() {
            return Err(HistoryGroupError::Empty);
        }

        let mut pending = HashSet::new();
        let mut assistant_index = 0;
        for (index, message) in messages.iter().enumerate() {
            match message {
                Message::Tool(result) => {
                    if !pending.remove(result.tool_call_id.as_str()) {
                        return Err(HistoryGroupError::UnexpectedToolResult { index });
                    }
                }
                _ if !pending.is_empty() => {
                    return Err(HistoryGroupError::MissingToolResults { assistant_index });
                }
                Message::Assistant(assistant) => {
                    assistant_index = index;
                    for call in &assistant.tool_calls {
                        if !pending.insert(call.id.as_str()) {
                            return Err(HistoryGroupError::DuplicateToolCallId { index });
                        }
                    }
                }
                _ => {}
            }
        }
        if !pending.is_empty() {
            return Err(HistoryGroupError::MissingToolResults { assistant_index });
        }

        Ok(Self {
            messages,
            input_tokens,
        })
    }

    pub fn messages(&self) -> &'a [Message] {
        self.messages
    }

    pub fn input_tokens(&self) -> u64 {
        self.input_tokens
    }
}
