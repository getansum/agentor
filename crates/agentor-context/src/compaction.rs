use std::fmt;

use agentor_model::Message;

use crate::HistoryGroup;

/// Независимая копия начальных ходов для подготовки сводки.
///
/// Вызывающий код хранит снимок и результат суммаризации вместе с ID исходных
/// сессии и ветки. Перед применением он проверяет эти ID: в разных ветках могут
/// быть одинаковые сообщения. Сверку и использование результата нужно выполнять
/// на одном актуальном снимке истории.
pub struct CompactionPrefix {
    groups: Vec<Vec<Message>>,
}

/// Представление истории для запроса: сводка, затем нескомпактизированные ходы.
pub struct CompactedHistory<'a> {
    pub summary: &'a str,
    pub tail: &'a [HistoryGroup<'a>],
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CompactionError {
    EmptyPrefix,
    TooFewGroups {
        required: usize,
        available: usize,
    },
    PrefixChanged {
        index: usize,
    },
    /// Сводка закрывает больше сообщений, чем есть в завершённой истории.
    BeyondHistory {
        messages: usize,
        available: usize,
    },
}

impl fmt::Display for CompactionError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EmptyPrefix => write!(formatter, "compaction prefix is empty"),
            Self::TooFewGroups {
                required,
                available,
            } => write!(
                formatter,
                "compaction requires {required} history groups, but only {available} are available"
            ),
            Self::BeyondHistory {
                messages,
                available,
            } => write!(
                formatter,
                "compaction covers {messages} messages, but only {available} are available"
            ),
            Self::PrefixChanged { index } => {
                write!(
                    formatter,
                    "compaction prefix changed at history group {index}"
                )
            }
        }
    }
}

impl std::error::Error for CompactionError {}

impl CompactionPrefix {
    /// Копирует ненулевое число первых групп из полной последовательности ходов.
    /// Вызывающий код передаёт один целый завершённый ход на группу и не включает
    /// активный ход. `HistoryGroup` проверяет полноту пар вызовов и результатов,
    /// но не определяет границы ходов.
    pub fn capture(history: &[HistoryGroup<'_>], groups: usize) -> Result<Self, CompactionError> {
        if groups == 0 {
            return Err(CompactionError::EmptyPrefix);
        }
        let prefix = history.get(..groups).ok_or(CompactionError::TooFewGroups {
            required: groups,
            available: history.len(),
        })?;
        Ok(Self {
            groups: prefix
                .iter()
                .map(|group| group.messages().to_vec())
                .collect(),
        })
    }

    /// Сообщения для суммаризации в исходном порядке и с исходными границами ходов.
    pub fn groups(&self) -> impl ExactSizeIterator<Item = &[Message]> + '_ {
        self.groups.iter().map(Vec::as_slice)
    }

    /// Сверяет захваченный префикс с текущими завершёнными ходами той же ветки.
    /// Проверяет сообщения и границы групп; оценка токенов может измениться.
    /// Вызывающий код передаёт сводку, подготовленную именно по этому снимку.
    /// Возвращает сводку и весь текущий хвост без изменения истории. Индекс
    /// изменённой группы в ошибке отсчитывается от нуля.
    pub fn apply<'a>(
        &self,
        summary: &'a str,
        history: &'a [HistoryGroup<'a>],
    ) -> Result<CompactedHistory<'a>, CompactionError> {
        let (prefix, tail) =
            history
                .split_at_checked(self.groups.len())
                .ok_or(CompactionError::TooFewGroups {
                    required: self.groups.len(),
                    available: history.len(),
                })?;
        for (index, (current, captured)) in prefix.iter().zip(self.groups()).enumerate() {
            if current.messages() != captured {
                return Err(CompactionError::PrefixChanged { index });
            }
        }
        Ok(CompactedHistory { summary, tail })
    }
}
