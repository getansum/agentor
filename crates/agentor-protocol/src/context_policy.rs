use std::num::NonZeroU32;

/// Когда и насколько сокращать контекст. Доли — проценты места, доступного входу.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ContextPolicy {
    /// Рабочий предел входа в токенах, если он меньше окна модели.
    pub max_input_tokens: Option<NonZeroU32>,
    /// Заполнение, с которого сокращаются старые результаты инструментов.
    pub reduce_at: u8,
    /// Заполнение, с которого начало истории заменяется сводкой.
    pub compact_at: u8,
    /// Заполнение, до которого сводка освобождает место.
    pub compact_to: u8,
}

impl Default for ContextPolicy {
    fn default() -> Self {
        Self {
            max_input_tokens: None,
            reduce_at: 66,
            compact_at: 90,
            compact_to: 50,
        }
    }
}

/// Поле [`ContextPolicy`] с недопустимым значением.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct InvalidContextPolicy {
    pub field: &'static str,
    pub message: &'static str,
}

impl ContextPolicy {
    /// Сводка должна освобождать место, иначе она готовилась бы на каждом запросе.
    pub fn validate(&self) -> Result<(), InvalidContextPolicy> {
        for (field, percent) in [
            ("reduce_at", self.reduce_at),
            ("compact_at", self.compact_at),
            ("compact_to", self.compact_to),
        ] {
            if !(1..=100).contains(&percent) {
                return Err(InvalidContextPolicy {
                    field,
                    message: "expected a percentage from 1 to 100",
                });
            }
        }
        if self.compact_to >= self.compact_at {
            return Err(InvalidContextPolicy {
                field: "compact_to",
                message: "expected a value smaller than compact_at",
            });
        }
        Ok(())
    }
}
