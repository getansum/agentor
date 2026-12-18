//! Validated MCP declarations and lazily connected clients.

mod client;
mod config;
mod oauth;
mod vault;

pub use client::{Catalog, Host, McpClient, McpError};
pub use config::{McpConfig, McpConfigError, McpServerId};
pub use oauth::OAuthError;
