use std::{collections::BTreeMap, fmt};

use serde::Deserialize;
use thiserror::Error;

/// A case-sensitive server identifier consisting of ASCII letters, digits, `_`, or `-`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpServerId(String);

impl McpServerId {
    /// Returns the identifier as declared in the configuration.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Validated declarations. Debug output deliberately omits launch fields.
#[derive(Default)]
pub struct McpConfig {
    server_ids: Vec<McpServerId>,
    servers: BTreeMap<String, Server>,
}

impl fmt::Debug for McpConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("McpConfig")
            .field("server_count", &self.server_ids.len())
            .finish()
    }
}

/// A declaration error that does not retain the source or any supplied strings.
#[derive(Debug, Error)]
pub enum McpConfigError {
    #[error("invalid MCP TOML syntax or schema")]
    Toml { byte_offset: Option<usize> },
    #[error(
        "MCP server ID must contain only ASCII letters, digits, underscores, or hyphens and cannot be empty"
    )]
    InvalidServerId,
    #[error("MCP stdio command must be nonblank and contain no NUL characters")]
    InvalidCommand,
    #[error("MCP stdio arguments must not contain NUL characters")]
    InvalidArgument,
    #[error(
        "MCP stdio environment names must be nonempty and contain neither '=' nor NUL characters"
    )]
    InvalidEnvironmentName,
    #[error("MCP stdio environment values must not contain NUL characters")]
    InvalidEnvironmentValue,
    #[error("MCP HTTP URL must use http or https and cannot contain credentials or a fragment")]
    InvalidHttpUrl,
    #[error("MCP bearer token needs an environment variable name and an HTTPS endpoint")]
    InvalidTokenConfiguration,
    #[error("MCP OAuth requires HTTPS and cannot be combined with bearer_token_env")]
    InvalidOAuth,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Config {
    servers: BTreeMap<String, Server>,
}

#[derive(Deserialize)]
#[serde(tag = "transport", rename_all = "kebab-case", deny_unknown_fields)]
pub(crate) enum Server {
    Stdio {
        command: String,
        #[serde(default)]
        args: Vec<String>,
        #[serde(default)]
        env: BTreeMap<String, String>,
    },
    Sse {
        url: String,
        bearer_token_env: Option<String>,
    },
    StreamableHttp {
        url: String,
        bearer_token_env: Option<String>,
        #[serde(default)]
        oauth: bool,
        client_id: Option<String>,
    },
}

impl McpConfig {
    /// Replace matching servers in full, never inheriting credentials or launch arguments.
    pub fn overlay(&mut self, layer: Self) {
        self.servers.extend(layer.servers);
        self.server_ids = self.servers.keys().cloned().map(McpServerId).collect();
    }

    /// Parses an explicitly supplied TOML document with a `servers` table:
    ///
    /// ```toml
    /// [servers.example]
    /// transport = "stdio"
    /// command = "example-server"
    /// args = ["--quiet"]
    /// env = { EXAMPLE_MODE = "local" }
    /// ```
    ///
    /// `args` and `env` are optional. An empty `servers` table is valid.
    /// Parsing does not resolve paths, read the environment, or start a process.
    pub fn from_toml(source: &str) -> Result<Self, McpConfigError> {
        let config: Config =
            toml::from_str(source).map_err(|error: toml::de::Error| McpConfigError::Toml {
                byte_offset: error.span().map(|span| span.start),
            })?;
        let mut server_ids = Vec::with_capacity(config.servers.len());
        for (id, server) in &config.servers {
            if id.is_empty()
                || !id
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
            {
                return Err(McpConfigError::InvalidServerId);
            }
            server.validate()?;
            server_ids.push(McpServerId(id.clone()));
        }
        Ok(Self {
            server_ids,
            servers: config.servers,
        })
    }

    /// Returns the validated identifiers in lexicographic order.
    pub fn server_ids(&self) -> &[McpServerId] {
        &self.server_ids
    }

    pub fn has_http_servers(&self) -> bool {
        self.servers
            .values()
            .any(|server| !matches!(server, Server::Stdio { .. }))
    }

    pub(crate) fn server(&self, id: &str) -> Option<&Server> {
        self.servers.get(id)
    }
}

impl Server {
    fn validate(&self) -> Result<(), McpConfigError> {
        let (command, args, env) = match self {
            Self::Sse {
                url,
                bearer_token_env,
            } => {
                return Self::StreamableHttp {
                    url: url.clone(),
                    bearer_token_env: bearer_token_env.clone(),
                    oauth: false,
                    client_id: None,
                }
                .validate();
            }
            Self::Stdio { command, args, env } => (command, args, env),
            Self::StreamableHttp {
                url,
                bearer_token_env,
                oauth,
                client_id,
            } => {
                if client_id.as_ref().is_some_and(|id| {
                    !*oauth || id.trim().is_empty() || id.contains(char::is_control)
                }) {
                    return Err(McpConfigError::InvalidOAuth);
                }
                let parsed = url::Url::parse(url).map_err(|_| McpConfigError::InvalidHttpUrl)?;
                if !matches!(parsed.scheme(), "http" | "https")
                    || parsed.host().is_none()
                    || !parsed.username().is_empty()
                    || parsed.password().is_some()
                    || parsed.fragment().is_some()
                {
                    return Err(McpConfigError::InvalidHttpUrl);
                }
                if *oauth && (!url.starts_with("https://") || bearer_token_env.is_some()) {
                    return Err(McpConfigError::InvalidOAuth);
                }
                if bearer_token_env.as_ref().is_some_and(|name| {
                    parsed.scheme() != "https"
                        || name.is_empty()
                        || !name
                            .bytes()
                            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
                }) {
                    return Err(McpConfigError::InvalidTokenConfiguration);
                }
                return Ok(());
            }
        };
        if command.trim().is_empty() || command.contains('\0') {
            return Err(McpConfigError::InvalidCommand);
        }
        if args.iter().any(|arg| arg.contains('\0')) {
            return Err(McpConfigError::InvalidArgument);
        }
        for (name, value) in env {
            if name.is_empty() || name.contains(['=', '\0']) {
                return Err(McpConfigError::InvalidEnvironmentName);
            }
            if value.contains('\0') {
                return Err(McpConfigError::InvalidEnvironmentValue);
            }
        }
        Ok(())
    }
}
