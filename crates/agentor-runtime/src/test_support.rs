//! Fixtures for client tests using fake model providers, never needed by applications.
use agentor_config::EditFormat;
use agentor_core::PermissionPolicy;
use agentor_model::ToolDefinition;

pub use crate::journal::Journal;
pub use crate::tools::{Editing, read_only_policy};
use crate::tools_host::GoalToolHost;

/// The read-only catalog a runtime session advertises, including the
/// host-owned `session_goal` tool that a bare `agentor-tools-host` catalog
/// cannot know about.
pub fn definitions() -> serde_json::Result<Vec<ToolDefinition>> {
    definitions_for(read_only_policy(), Editing::default().format)
}

/// The catalog a runtime session advertises for `policy` and `format`.
pub fn definitions_for(
    policy: PermissionPolicy,
    format: EditFormat,
) -> serde_json::Result<Vec<ToolDefinition>> {
    crate::tools::hosted_definitions(policy, format, &GoalToolHost)
}
