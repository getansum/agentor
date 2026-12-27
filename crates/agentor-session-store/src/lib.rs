//! Saved sessions over the Agentor Environment.
//!
//! A conversation is its tape ([`SessionTape`]): append-only records with the
//! states cached beside them (docs/session-event-log.md). Everything a session
//! keeps is on it: the dialogue, attempts ([`ExternalActions`]), the editable
//! input queue ([`PendingInput`]), memory captures ([`CaptureOutbox`]) and the
//! settings the catalog shows ([`SessionCatalog`]). [`saved_sessions`] reads
//! and answers sessions without opening them.
//!
//! The crate never runs a model, a tool or a process.

mod catalog;
pub mod effects;
mod memory_capture;
mod pending_input;
pub mod quality;
mod question;
mod rewind;
pub mod saved_sessions;
mod settings;
mod subscription;
pub mod tape;

pub use agentor_protocol::{
    ExternalActionExecution, ExternalActionKind, ExternalActionStatus, WorkItemPublication,
};
pub use catalog::{CatalogError, SessionCatalog};
pub use effects::{
    AttemptNumber, ExternalAction, ExternalActionAttempt, ExternalActionError, ExternalActions,
    Recovery,
};
pub use memory_capture::{CaptureCandidate, CaptureIntent, CaptureOutbox};
pub use pending_input::{InputKind, PendingInput, PendingMessage};
pub use question::{AnswerValue, QuestionCheckpoint, SavedAnswer};
pub use saved_sessions::SessionReadError;
pub use settings::new_change_id;
pub use subscription::{SessionSubscription, TapeFollower};
pub use tape::{
    FOLLOW_UPS_STATE, QUEUE_STATE, SessionTape, SharedEnvironment, TASKS_STATE, TapeEntry,
    TapeError,
};
