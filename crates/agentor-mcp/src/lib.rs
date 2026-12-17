//! Validated MCP declarations and lazily connected clients.

mod client;
mod config;

pub use client::{Catalog, McpClient, McpError};
pub use config::{McpConfig, McpConfigError, McpServerId};
