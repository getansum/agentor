use std::{
    fmt, io,
    path::{Path, PathBuf},
};

use agentor_mcp::{McpConfig, McpConfigError};
use thiserror::Error;

use crate::local_toml::{format_location, line_and_column, read_source};

pub struct McpSummary(McpConfig);

impl McpSummary {
    pub fn servers(&self) -> Vec<&str> {
        self.0.server_ids().iter().map(|id| id.as_str()).collect()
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

pub fn check(path: &Path) -> Result<McpSummary, McpCheckError> {
    tracing::info!(event = "mcp_check_started", path = %path.display());
    let input = read_source(path)
        .map_err(|source| McpCheckError::Read {
            path: path.to_owned(),
            source,
        })
        .inspect_err(
            |_| tracing::warn!(event = "mcp_check_failed", stage = "read", path = %path.display()),
        )?;
    McpConfig::from_toml(&input)
        .inspect(|config| tracing::info!(event = "mcp_check_finished", server_count = config.server_ids().len()))
        .map(McpSummary)
        .map_err(|source| {
            let location = match source {
                McpConfigError::Toml { byte_offset } => {
                    byte_offset.map(|offset| line_and_column(&input, offset))
                }
                _ => None,
            };
            McpCheckError::Config {
                path: path.to_owned(),
                location,
                source,
            }
        }).inspect_err(|_| tracing::warn!(event = "mcp_check_failed", stage = "validate", path = %path.display()))
}
