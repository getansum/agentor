use std::fmt;

use crate::HistoryGroup;

/// Все размеры заданы в токенах. Оценки для частей входа предоставляет вызывающий код.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ContextBudget {
    pub window: u64,
    pub response_reserve: u64,
    pub protocol_reserve: u64,
    /// Предел входа, если он меньше места, оставшегося в окне после резервов.
    pub max_input: Option<u64>,
}

/// Актуальные обязательные данные и их суммарная стоимость во входе.
/// Включите в оценку прочие обязательные данные запроса, например схемы инструментов.
#[derive(Clone, Copy)]
pub struct RequiredContext<'a> {
    pub instructions: &'a str,
    pub current_goal: &'a str,
    pub input_tokens: u64,
}

/// Представление исходных данных для одного запроса. История остаётся у вызывающего кода.
pub struct ContextSelection<'a> {
    pub required: RequiredContext<'a>,
    pub history: &'a [HistoryGroup<'a>],
    pub omitted_prefix_groups: usize,
    /// Оценка обязательной части и выбранной истории, без резервов.
    pub input_tokens: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum BudgetError {
    ReservesExceedWindow,
    RequiredContextTooLarge { required: u64, available: u64 },
}

impl fmt::Display for BudgetError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ReservesExceedWindow => write!(formatter, "token reserves exceed model window"),
            Self::RequiredContextTooLarge {
                required,
                available,
            } => write!(
                formatter,
                "required context needs {required} input tokens, but only {available} are available"
            ),
        }
    }
}

impl std::error::Error for BudgetError {}

impl ContextBudget {
    /// Место для входа: окно без резервов, но не больше `max_input`.
    pub fn available_input(&self) -> Result<u64, BudgetError> {
        let available = self
            .window
            .checked_sub(self.response_reserve)
            .and_then(|remaining| remaining.checked_sub(self.protocol_reserve))
            .ok_or(BudgetError::ReservesExceedWindow)?;
        Ok(self.max_input.map_or(available, |max| available.min(max)))
    }

    /// Выбирает самый длинный непрерывный суффикс истории в пределах бюджета.
    /// Группы передаются от старых к новым. Если последняя группа не помещается,
    /// история в результате пуста. Обязательная часть возвращается целиком.
    /// Не меняет исходную историю и не строит сводку.
    pub fn select<'a>(
        self,
        required: RequiredContext<'a>,
        history: &'a [HistoryGroup<'a>],
    ) -> Result<ContextSelection<'a>, BudgetError> {
        let available = self.available_input()?;
        let mut remaining = available.checked_sub(required.input_tokens).ok_or(
            BudgetError::RequiredContextTooLarge {
                required: required.input_tokens,
                available,
            },
        )?;

        let mut start = history.len();
        for group in history.iter().rev() {
            let Some(after_group) = remaining.checked_sub(group.input_tokens()) else {
                break;
            };
            remaining = after_group;
            start -= 1;
        }

        Ok(ContextSelection {
            required,
            history: &history[start..],
            omitted_prefix_groups: start,
            input_tokens: available - remaining,
        })
    }
}
