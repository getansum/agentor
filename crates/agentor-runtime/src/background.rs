//! In-memory background services. Each instance owns its own task ID namespace.
//! Keep task handles for observation and cancellation across service boundaries.

mod prompt;
mod workflow;

pub use prompt::{BackgroundPrompts, PromptError, PromptTaskHandle};
pub use workflow::{WorkflowTaskHandle, WorkflowTaskSnapshot, WorkflowTasks};
