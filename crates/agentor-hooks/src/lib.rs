//! Локальный выбор декларативных наблюдателей и ограничений записи.
//!
//! Реестр принимает типизированные определения и возвращает данные о совпадениях.
//! Вызывающий код владеет событиями, проверяет свои разрешения и использует результаты.

mod config;
mod definition;
mod event;
mod registry;

pub use definition::{HookAction, HookDefinition, HookId, InvalidHookId, Observation, WriteScope};
pub use event::{Event, InvalidProjectPath, ProjectPath};
pub use registry::{
    DuplicateHookId, Evaluation, EventOrigin, HookRegistry, MatchedRestriction,
    RestrictionDecision, SelectedObserver,
};

#[cfg(test)]
mod tests;
pub use config::HookConfigError;
