use std::{error::Error, io};

use agentor_mcp::{Catalog, McpClient};
use agentor_model::ToolDefinition;
use serde::Deserialize;
use serde_json::{Map, Value, json};

pub fn definitions() -> serde_json::Result<Vec<ToolDefinition>> {
    let catalog = |name, description| {
        json!({"name":name,"description":description,"parameters":{
            "type":"object","required":["server"],"additionalProperties":false,"properties":{"server":{"type":"string"},"cursor":{"type":"string"}}
        }})
    };
    serde_json::from_value(json!([
        super::path_definition("mcp_servers", "List MCP servers configured for this workspace.", &[]),
        catalog("mcp_tools", "List tools and input schemas from one MCP server."),
        catalog("mcp_resources", "List resources from one MCP server."),
        catalog("mcp_resource_templates", "List resource templates from one MCP server."),
        catalog("mcp_prompts", "List reusable prompts from one MCP server."),
        super::path_definition("mcp_read_resource", "Read a resource URI exposed by a configured MCP server.", &["server", "uri"]),
        {"name":"mcp_get_prompt","description":"Render a prompt exposed by a configured MCP server.","parameters":{
            "type":"object","required":["server","name","arguments"],"additionalProperties":false,"properties":{
                "server":{"type":"string"},"name":{"type":"string"},"arguments":{"type":"object"}}
        }},
        {"name":"mcp_call","description":"Call a tool by server and exact tool name. Use arguments matching the schema from mcp_tools.","parameters":{
            "type":"object","required":["server","tool","arguments"],"additionalProperties":false,
            "properties":{"server":{"type":"string"},"tool":{"type":"string"},"arguments":{"type":"object"}}
        }}
    ]))
}

pub fn handles(name: &str) -> bool {
    matches!(
        name,
        "mcp_servers"
            | "mcp_tools"
            | "mcp_call"
            | "mcp_resources"
            | "mcp_resource_templates"
            | "mcp_prompts"
            | "mcp_read_resource"
            | "mcp_get_prompt"
    )
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Empty {}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Tools {
    server: String,
    cursor: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Call {
    server: String,
    tool: String,
    arguments: Map<String, Value>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Resource {
    server: String,
    uri: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Prompt {
    server: String,
    name: String,
    arguments: Map<String, Value>,
}

/// Execute against an authorized client. Before a call with side effects, the
/// host callback can require approval; any error prevents the call.
pub async fn invoke<F>(
    client: &mut McpClient,
    name: &str,
    args: Value,
    approve: impl FnOnce(String, String, &Map<String, Value>) -> F,
) -> Result<Value, Box<dyn Error>>
where
    F: Future<Output = Result<(), Box<dyn Error>>>,
{
    match name {
        "mcp_servers" => {
            let _: Empty = super::decode(args)?;
            Ok(json!({"servers":client.servers()}))
        }
        "mcp_tools" => {
            let args: Tools = super::decode(args)?;
            Ok(client.tools(&args.server, args.cursor).await?)
        }
        "mcp_resources" | "mcp_resource_templates" | "mcp_prompts" => {
            let args: Tools = super::decode(args)?;
            let kind = match name {
                "mcp_resources" => Catalog::Resources,
                "mcp_resource_templates" => Catalog::ResourceTemplates,
                _ => Catalog::Prompts,
            };
            Ok(client.catalog(&args.server, kind, args.cursor).await?)
        }
        "mcp_read_resource" => {
            let args: Resource = super::decode(args)?;
            Ok(client.resource(&args.server, args.uri).await?)
        }
        "mcp_get_prompt" => {
            let args: Prompt = super::decode(args)?;
            Ok(client
                .prompt(&args.server, args.name, args.arguments)
                .await?)
        }
        "mcp_call" => {
            let args: Call = super::decode(args)?;
            if !client.servers().contains(&args.server.as_str()) || args.tool.trim().is_empty() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "unknown MCP server or empty tool name",
                )
                .into());
            }
            approve(args.server.clone(), args.tool.clone(), &args.arguments).await?;
            Ok(client.call(&args.server, args.tool, args.arguments).await?)
        }
        _ => Err(io::Error::new(io::ErrorKind::InvalidInput, "unknown MCP operation").into()),
    }
}
