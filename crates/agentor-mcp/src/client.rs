use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    time::Duration,
};

use rmcp::{
    RoleClient, ServiceExt,
    model::{
        CallToolRequestParams, CallToolResponse, GetPromptRequestParams, GetPromptResponse,
        PaginatedRequestParams, ReadResourceRequestParams, ReadResourceResponse, Tool,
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

const DEADLINE: Duration = Duration::from_secs(30);
const MAX_OUTPUT: usize = 64 * 1024;

#[derive(Debug, Error)]
pub enum McpError {
    #[error("unknown MCP server")]
    UnknownServer,
    #[error("MCP connection could not be established")]
    Connect,
    #[error("MCP operation did not complete; an attempted tool call may have taken effect")]
    Operation,
    #[error("MCP operation timed out; an attempted tool call may have taken effect")]
    Timeout,
    #[error("MCP server returned more data than can be included in a tool result")]
    OutputLimit,
    #[error("MCP server needs a follow-up request that this client does not support")]
    FollowUp,
    #[error("configured MCP bearer token is missing or invalid")]
    Token,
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
    connections: BTreeMap<String, RunningService<RoleClient, ()>>,
}

impl McpClient {
    pub fn new(root: &Path, config: McpConfig) -> Self {
        Self {
            root: root.to_owned(),
            config,
            connections: BTreeMap::new(),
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

    /// One protocol page, with the server cursor for the next page.
    pub async fn tools(&mut self, server: &str, cursor: Option<String>) -> Result<Value, McpError> {
        let connection = self.connection(server).await?;
        let params =
            cursor.map(|cursor| PaginatedRequestParams::default().with_cursor(Some(cursor)));
        let page = tokio::time::timeout(DEADLINE, connection.list_tools(params))
            .await
            .map_err(|_| McpError::Timeout)?
            .map_err(|_| McpError::Operation)?;
        let tools = page
            .tools
            .into_iter()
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
        bounded(json!({"tools":tools,"next_cursor":page.next_cursor}))
    }

    pub async fn call(
        &mut self,
        server: &str,
        tool: String,
        arguments: Map<String, Value>,
    ) -> Result<Value, McpError> {
        let connection = self.connection(server).await?;
        let params = CallToolRequestParams::new(tool).with_arguments(arguments);
        let result = tokio::time::timeout(DEADLINE, connection.call_tool_once(params))
            .await
            .map_err(|_| McpError::Timeout)?
            .map_err(|_| McpError::Operation)?;
        let CallToolResponse::Complete(result) = result else {
            return Err(McpError::FollowUp);
        };
        bounded(serde_json::to_value(result).map_err(|_| McpError::Operation)?)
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
        let result = within_deadline(
            self.connection(server)
                .await?
                .read_resource_once(ReadResourceRequestParams::new(uri)),
        )
        .await?;
        let ReadResourceResponse::Complete(resource) = result else {
            return Err(McpError::FollowUp);
        };
        bounded(serde_json::to_value(resource).map_err(|_| McpError::Operation)?)
    }

    pub async fn prompt(
        &mut self,
        server: &str,
        name: String,
        arguments: Map<String, Value>,
    ) -> Result<Value, McpError> {
        let params = GetPromptRequestParams::new(name).with_arguments(arguments);
        let result =
            within_deadline(self.connection(server).await?.get_prompt_once(params)).await?;
        let GetPromptResponse::Complete(prompt) = result else {
            return Err(McpError::FollowUp);
        };
        bounded(serde_json::to_value(prompt).map_err(|_| McpError::Operation)?)
    }

    async fn connection(&mut self, id: &str) -> Result<&RunningService<RoleClient, ()>, McpError> {
        if self
            .connections
            .get(id)
            .is_none_or(RunningService::is_closed)
        {
            self.connections.remove(id);
            let server = self.config.server(id).ok_or(McpError::UnknownServer)?;
            let connection = tokio::time::timeout(DEADLINE, self.connect(server))
                .await
                .map_err(|_| McpError::Timeout)??;
            self.connections.insert(id.to_owned(), connection);
        }
        self.connections.get(id).ok_or(McpError::Connect)
    }

    async fn connect(&self, server: &Server) -> Result<RunningService<RoleClient, ()>, McpError> {
        match server {
            Server::Stdio { command, args, env } => {
                let mut command = tokio::process::Command::new(command);
                command
                    .current_dir(&self.root)
                    .args(args)
                    .envs(env)
                    .stderr(std::process::Stdio::null());
                let transport = TokioChildProcess::new(command).map_err(|_| McpError::Connect)?;
                ().serve(transport).await.map_err(|_| McpError::Connect)
            }
            Server::StreamableHttp {
                url,
                bearer_token_env,
            } => {
                let mut config = StreamableHttpClientTransportConfig::with_uri(url.as_str());
                if let Some(name) = bearer_token_env {
                    let token = std::env::var(name).map_err(|_| McpError::Token)?;
                    if token.is_empty()
                        || !token.bytes().all(|byte| {
                            byte.is_ascii_alphanumeric()
                                || matches!(byte, b'-' | b'_' | b'.' | b'~' | b'+' | b'/' | b'=')
                        })
                    {
                        return Err(McpError::Token);
                    }
                    config = config.auth_header(token);
                }
                let client = reqwest::Client::builder()
                    .redirect(reqwest::redirect::Policy::none())
                    .retry(reqwest::retry::never())
                    .build()
                    .map_err(|_| McpError::Connect)?;
                let transport = StreamableHttpClientTransport::with_client(client, config);
                ().serve(transport).await.map_err(|_| McpError::Connect)
            }
        }
    }
}

async fn within_deadline<T, E>(
    operation: impl std::future::Future<Output = Result<T, E>>,
) -> Result<T, McpError> {
    tokio::time::timeout(DEADLINE, operation)
        .await
        .map_err(|_| McpError::Timeout)?
        .map_err(|_| McpError::Operation)
}

async fn response<T: serde::Serialize, E>(
    operation: impl std::future::Future<Output = Result<T, E>>,
) -> Result<Value, McpError> {
    bounded(
        serde_json::to_value(within_deadline(operation).await?).map_err(|_| McpError::Operation)?,
    )
}

fn bounded(value: Value) -> Result<Value, McpError> {
    if value.to_string().len() > MAX_OUTPUT {
        return Err(McpError::OutputLimit);
    }
    Ok(value)
}
