//! The tool host's services that belong to the session runtime: the goal tool
//! schema and MCP discovery from user and project configuration.

use std::path::Path;

use agentor_model::ToolDefinition;
use agentor_tools_host::host::{HostGoalTool, HostMcpConfig};

/// The `session_goal` tool: its schema is the runtime's, and its handler runs
/// in the turn executor rather than in the dispatcher.
pub(crate) struct GoalToolHost;

impl HostGoalTool for GoalToolHost {
    fn definition(&self, source_reports: bool) -> ToolDefinition {
        crate::goal::tool::definition(source_reports)
    }
}

/// MCP discovery from the user's and the project's configuration files.
pub(crate) struct McpConfigHost;

impl HostMcpConfig for McpConfigHost {
    fn discover(
        &self,
        home: Option<&Path>,
        root: &Path,
    ) -> Result<Option<agentor_mcp::McpClient>, String> {
        let config = crate::mcp_check::discover(home, root)
            .map_err(|error| error.to_string())?
            .into_config();
        Ok((!config.server_ids().is_empty()).then(|| agentor_mcp::McpClient::new(root, config)))
    }
}
