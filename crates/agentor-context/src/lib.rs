//! Сборка контекста модели, бюджет токенов и компактизация.

mod budget;
mod compaction;
mod history;
#[cfg(test)]
mod tests;

pub use budget::{BudgetError, ContextBudget, ContextSelection, RequiredContext};
pub use compaction::{CompactedHistory, CompactionError, CompactionPrefix};
pub use history::{HistoryGroup, HistoryGroupError};
