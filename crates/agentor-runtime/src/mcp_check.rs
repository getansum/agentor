use std::{
    fmt, io,
    path::{Path, PathBuf},
};

use agentor_mcp::{McpConfig, McpConfigError};
use thiserror::Error;

use crate::local_toml::{format_location, line_and_column, read_source};
mod edit;
pub use edit::{Layer, add_remote, remove};

pub struct McpSummary(McpConfig);

impl McpSummary {
    pub fn status(&self, server: &str) -> Result<&'static str, agentor_mcp::OAuthError> {
        self.0.auth_status(server)
    }

    pub async fn login(&self, server: &str) -> Result<(), agentor_mcp::OAuthError> {
        self.0.login(server).await
    }

    pub async fn logout(&self, server: &str) -> Result<(), agentor_mcp::OAuthError> {
        self.0.logout(server).await
    }

    /// Inspect one page without invoking a tool.
    pub async fn tools(
        self,
        root: &Path,
        server: &str,
        cursor: Option<String>,
    ) -> Result<serde_json::Value, agentor_mcp::McpError> {
        agentor_mcp::McpClient::new(root, self.0)
            .tools(server, cursor)
            .await
    }

    pub fn servers(&self) -> Vec<&str> {
        self.0.server_ids().iter().map(|id| id.as_str()).collect()
    }

    /// A single explicit operator invocation, returning the entire protocol result.
    pub async fn call(
        self,
        root: &Path,
        server: &str,
        tool: String,
        arguments: serde_json::Map<String, serde_json::Value>,
    ) -> Result<serde_json::Value, agentor_mcp::McpError> {
        agentor_mcp::McpClient::new(root, self.0)
            .call(server, tool, arguments)
            .await
    }

    pub(crate) fn into_config(self) -> McpConfig {
        self.0
    }
}

impl fmt::Display for McpSummary {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let ids = self.0.server_ids();
        let kind = if self.0.has_http_servers() {
            "MCP servers"
        } else {
            "MCP stdio servers"
        };
        writeln!(f, "{kind}: {}", ids.len())?;
        f.debug_list()
            .entries(ids.iter().map(|id| id.as_str()))
            .finish()
    }
}

#[derive(Debug, Error)]
pub enum McpCheckError {
    #[error("could not read MCP file {path:?}: {source}")]
    Read {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error("invalid MCP file {path:?}{}: {source}", format_location(*.location))]
    Config {
        path: PathBuf,
        location: Option<(usize, usize)>,
        #[source]
        source: McpConfigError,
    },
}

/// Inspect declarations only. Callers must authorize the workspace before connecting.
pub fn discover(home: Option<&Path>, root: &Path) -> Result<McpSummary, McpCheckError> {
    let mut merged = McpConfig::default();
    for path in [
        home.map(|dir| Layer::Global.path(dir)),
        Some(Layer::Project.path(root)),
        Some(Layer::Local.path(root)),
    ]
    .into_iter()
    .flatten()
    {
        match read_source(&path) {
            Ok(input) => merged.overlay(parse(&path, &input)?.into_config()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(source) => return Err(McpCheckError::Read { path, source }),
        }
    }
    Ok(McpSummary(merged))
}

impl McpSummary {
    pub(crate) fn into_client(self, root: &Path) -> agentor_mcp::McpClient {
        agentor_mcp::McpClient::new(root, self.0)
    }
}

pub fn check(path: &Path) -> Result<McpSummary, McpCheckError> {
    agentor_diagnostics::info!(event = "mcp_check_started", path = %path.display());
    let input = read_source(path)
        .map_err(|source| McpCheckError::Read {
            path: path.to_owned(),
            source,
        })
        .inspect_err(
            |_| agentor_diagnostics::warn!(event = "mcp_check_failed", stage = "read", path = %path.display()),
        )?;
    parse(path, &input)
}

fn parse(path: &Path, input: &str) -> Result<McpSummary, McpCheckError> {
    McpConfig::from_toml(input)
        .inspect(|config| agentor_diagnostics::info!(event = "mcp_check_finished", server_count = config.server_ids().len()))
        .map(McpSummary)
        .map_err(|source| {
            let location = match source {
                McpConfigError::Toml { byte_offset } => {
                    byte_offset.map(|offset| line_and_column(input, offset))
                }
                _ => None,
            };
            McpCheckError::Config {
                path: path.to_owned(),
                location,
                source,
            }
        }).inspect_err(|_| agentor_diagnostics::warn!(event = "mcp_check_failed", stage = "validate", path = %path.display()))
}
