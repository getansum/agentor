use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
    sync::Arc,
};

use rmcp::{
    RoleClient, ServiceExt,
    model::{
        CallToolRequestParams, CallToolResponse, GetPromptRequestParams, PaginatedRequestParams,
        ProgressToken, ReadResourceRequestParams, RequestMetaObject, Tool,
    },
    service::RunningService,
    transport::{
        StreamableHttpClientTransport, TokioChildProcess,
        streamable_http_client::StreamableHttpClientTransportConfig,
    },
};
use serde_json::{Map, Value, json};
use thiserror::Error;

use crate::{McpConfig, config::Server};

mod diagnostic;
mod handler;
mod management;
mod sse;
use handler::Handler;
pub use handler::Host;
type Connection = RunningService<RoleClient, Handler>;
type HostSlot = Arc<std::sync::Mutex<Option<(String, tokio::sync::mpsc::UnboundedSender<Host>)>>>;
const PAGE_TARGET: usize = 64 * 1024;

#[derive(Debug, Error)]
pub enum McpError {
    #[error(transparent)]
    OAuth(#[from] crate::OAuthError),
    #[error("unknown MCP server")]
    UnknownServer,
    #[error("MCP connection could not be established")]
    Connect,
    #[error("MCP server rejected the request (JSON-RPC {0})")]
    Rejected(i32),
    #[error(
        "MCP connection closed; the operation may have taken effect. Reconnect before continuing"
    )]
    Closed,
    #[error("MCP server returned an incompatible response for {0}")]
    Decode(&'static str),
    #[error("MCP operation did not complete; an attempted tool call may have taken effect")]
    Operation,
    #[error("MCP server or tool disabled by operator")]
    Disabled,
    #[error("invalid MCP management command")]
    InvalidCommand,
    #[error("invalid or stale MCP tool catalog cursor")]
    InvalidCursor,
    #[error("configured MCP bearer token is missing or invalid")]
    Token,
}

// Do not copy server-supplied messages, URLs or request bodies to diagnostics.
impl From<rmcp::ServiceError> for McpError {
    fn from(error: rmcp::ServiceError) -> Self {
        match error {
            rmcp::ServiceError::McpError(e) => Self::Rejected(e.code.0),
            rmcp::ServiceError::TransportClosed => Self::Closed,
            rmcp::ServiceError::ResponseDecode { method, .. } => Self::Decode(method),
            _ => Self::Operation,
        }
    }
}

pub enum Catalog {
    Resources,
    ResourceTemplates,
    Prompts,
}

/// Owns the connections of one workspace session. Callers authorize operations
/// before invoking this client. An interrupted call is never automatically retried.
pub struct McpClient {
    root: PathBuf,
    config: McpConfig,
    connections: BTreeMap<String, Connection>,
    disabled: BTreeSet<String>,
    denied: BTreeSet<(String, String)>,
    failures: BTreeMap<String, String>,
    host: HostSlot,
    interactive: bool,
    sequence: u64,
}

impl McpClient {
    pub fn new(root: &Path, config: McpConfig) -> Self {
        Self {
            root: root.to_owned(),
            config,
            connections: BTreeMap::new(),
            disabled: Default::default(),
            denied: Default::default(),
            failures: Default::default(),
            host: Default::default(),
            interactive: false,
            sequence: 0,
        }
    }

    pub fn servers(&self) -> Vec<&str> {
        self.config
            .server_ids()
            .iter()
            .map(|id| id.as_str())
            .collect()
    }

    pub fn disconnect(&mut self) {
        self.connections.clear();
    }

    /// Set before discovery so a cached connection negotiates the correct capabilities.
    pub fn set_interactive(&mut self, enabled: bool) {
        if self.interactive != enabled {
            self.disconnect();
            self.interactive = enabled;
        }
    }

    /// Large protocol pages are split at tool boundaries. Continuations re-read
    /// only the catalog and check its digest before skipping any entries.
    pub async fn tools(&mut self, server: &str, cursor: Option<String>) -> Result<Value, McpError> {
        let (cursor, offset, digest) = match cursor
            .as_deref()
            .and_then(|c| c.strip_prefix("agentor-page:"))
        {
            Some(encoded) => {
                serde_json::from_str::<(Option<String>, usize, Option<String>)>(encoded)
                    .map_err(|_| McpError::InvalidCursor)?
            }
            None => (cursor, 0, None),
        };
        let connection = self.connection(server).await?;
        let params = cursor
            .clone()
            .map(|cursor| PaginatedRequestParams::default().with_cursor(Some(cursor)));
        let page = connection.list_tools(params).await?;
        let tools = page
            .tools
            .into_iter()
            .filter(|t| self.check_tool(server, &t.name).is_ok())
            .map(
                |Tool {
                     name,
                     description,
                     input_schema,
                     ..
                 }| {
                    json!({"name":name,"description":description,"input_schema":input_schema})
                },
            )
            .collect::<Vec<_>>();
        tool_page(tools, cursor, page.next_cursor, offset, digest.as_deref())
    }

    pub async fn call(
        &mut self,
        server: &str,
        tool: String,
        arguments: Map<String, Value>,
    ) -> Result<Value, McpError> {
        self.check_tool(server, &tool)?;
        self.sequence += 1;
        let mut params = CallToolRequestParams::new(tool).with_arguments(arguments);
        params.meta = Some(RequestMetaObject::with_progress_token(ProgressToken(
            rmcp::model::NumberOrString::String(self.sequence.to_string().into()),
        )));
        let connection = self.connection(server).await?;
        connection.service().call(connection, params).await
    }

    pub async fn catalog(
        &mut self,
        server: &str,
        kind: Catalog,
        cursor: Option<String>,
    ) -> Result<Value, McpError> {
        let connection = self.connection(server).await?;
        let params =
            cursor.map(|cursor| PaginatedRequestParams::default().with_cursor(Some(cursor)));
        match kind {
            Catalog::Resources => response(connection.list_resources(params)).await,
            Catalog::ResourceTemplates => {
                response(connection.list_resource_templates(params)).await
            }
            Catalog::Prompts => response(connection.list_prompts(params)).await,
        }
    }

    pub async fn resource(&mut self, server: &str, uri: String) -> Result<Value, McpError> {
        response(
            self.connection(server)
                .await?
                .read_resource(ReadResourceRequestParams::new(uri)),
        )
        .await
    }

    pub async fn prompt(
        &mut self,
        server: &str,
        name: String,
        arguments: Map<String, Value>,
    ) -> Result<Value, McpError> {
        let params = GetPromptRequestParams::new(name).with_arguments(arguments);
        response(self.connection(server).await?.get_prompt(params)).await
    }

    async fn connection(&mut self, id: &str) -> Result<&Connection, McpError> {
        if self.disabled.contains(id) {
            return Err(McpError::Disabled);
        }
        if self
            .connections
            .get(id)
            .is_none_or(RunningService::is_closed)
        {
            self.connections.remove(id);
            let server = self.config.server(id).ok_or(McpError::UnknownServer)?;
            let opening: std::pin::Pin<
                Box<dyn Future<Output = Result<Connection, McpError>> + Send + '_>,
            > = Box::pin(self.connect(id, server));
            let connection = opening.await.inspect_err(|e| {
                self.failures.insert(id.to_owned(), e.to_string());
            })?;
            self.failures.remove(id);
            self.connections.insert(id.to_owned(), connection);
        }
        self.connections.get(id).ok_or(McpError::Connect)
    }

    async fn connect(&self, id: &str, server: &Server) -> Result<Connection, McpError> {
        let handler = Handler::new(id, &self.root, self.host.clone(), self.interactive);
        match server {
            Server::Sse {
                url,
                bearer_token_env,
            } => {
                let transport =
                    sse::Legacy::open(url, bearer_token_env.as_deref().map(bearer).transpose()?)
                        .await?;
                handler
                    .serve(transport)
                    .await
                    .map_err(|_| McpError::Connect)
            }
            Server::Stdio { command, args, env } => {
                let mut command = tokio::process::Command::new(command);
                command
                    .current_dir(&self.root)
                    .args(args)
                    .envs(env)
                    .stderr(std::process::Stdio::null());
                let transport = TokioChildProcess::new(command).map_err(|_| McpError::Connect)?;
                handler
                    .serve(transport)
                    .await
                    .map_err(|_| McpError::Connect)
            }
            Server::StreamableHttp {
                url,
                bearer_token_env,
                oauth,
                client_id,
            } => {
                let mut config = StreamableHttpClientTransportConfig::with_uri(url.as_str());
                if let Some(name) = bearer_token_env {
                    config = config.auth_header(bearer(name)?);
                }
                let client = reqwest::Client::builder()
                    .redirect(reqwest::redirect::Policy::none())
                    .retry(reqwest::retry::never())
                    .build()
                    .map_err(|_| McpError::Connect)?;
                if bearer_token_env.is_none()
                    && let Some(manager) =
                        crate::oauth::restore(id, url, *oauth, client_id.as_deref()).await?
                {
                    let client = rmcp::transport::auth::AuthClient::new(client, manager);
                    let transport = StreamableHttpClientTransport::with_client(client, config);
                    return handler
                        .serve(transport)
                        .await
                        .map_err(|_| McpError::Connect);
                }
                let transport = StreamableHttpClientTransport::with_client(client, config);
                handler
                    .serve(transport)
                    .await
                    .map_err(|_| McpError::Connect)
            }
        }
    }
}

fn bearer(name: &str) -> Result<String, McpError> {
    let token = std::env::var(name).map_err(|_| McpError::Token)?;
    if token.is_empty()
        || !token.bytes().all(|b| {
            b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~' | b'+' | b'/' | b'=')
        })
    {
        return Err(McpError::Token);
    }
    Ok(token)
}

async fn response<T: serde::Serialize>(
    operation: impl std::future::Future<Output = Result<T, rmcp::ServiceError>>,
) -> Result<Value, McpError> {
    serde_json::to_value(operation.await?).map_err(|_| McpError::Operation)
}

fn tool_page(
    tools: Vec<Value>,
    cursor: Option<String>,
    next: Option<String>,
    offset: usize,
    expected: Option<&str>,
) -> Result<Value, McpError> {
    let bytes = serde_json::to_vec(&tools).map_err(|_| McpError::Operation)?;
    let digest = blake3::hash(&bytes).to_hex();
    if offset > tools.len() || expected.is_some_and(|value| value != digest.as_str()) {
        return Err(McpError::InvalidCursor);
    }
    let continuation =
        |index: usize| format!("agentor-page:{}", json!([cursor, index, digest.as_str()]));
    let next = next.map(|value| {
        if value.starts_with("agentor-page:") {
            format!("agentor-page:{}", json!([value, 0, null]))
        } else {
            value
        }
    });
    let overhead = json!({"tools":[],"next_cursor":continuation(tools.len())})
        .to_string()
        .len()
        .max(json!({"tools":[],"next_cursor":next}).to_string().len());
    let mut size = overhead;
    let mut batch = Vec::new();
    for (index, tool) in tools.into_iter().enumerate().skip(offset) {
        size += tool.to_string().len() + usize::from(!batch.is_empty());
        if size > PAGE_TARGET && !batch.is_empty() {
            return Ok(json!({"tools":batch,"next_cursor":continuation(index)}));
        }
        batch.push(tool);
    }
    Ok(json!({"tools":batch,"next_cursor":next}))
}
