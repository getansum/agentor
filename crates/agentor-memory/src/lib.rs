//! Локальное SQLite-хранилище личной долговременной памяти.
//!
//! Вызывающий код определяет разрешённые области и передаёт конкретную область
//! каждой операции. Хранилище не открывает общие Markdown-записи проекта.

mod contract;
mod recall;
mod sqlite;

pub use contract::{
    AutomaticOutcome, MemoryDeleteOutcome, MemoryEntry, MemoryError, MemoryId, MemoryScope,
    MemorySource, MemoryUpdateOutcome, Provenance, ScopeId,
};
pub use recall::recall_terms;
pub use sqlite::{CaptureAdmission, CaptureBatch, ConsolidationPreview, MemoryStore};
