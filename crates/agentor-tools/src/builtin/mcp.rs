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
        {"name":"mcp_complete","description":"Complete a prompt or resource template argument.","parameters":{"type":"object","required":["server","kind","target","argument","value"],"additionalProperties":false,"properties":{"server":{"type":"string"},"kind":{"type":"string","enum":["prompt","resource"]},"target":{"type":"string"},"argument":{"type":"string"},"value":{"type":"string"}}}},
        {"name":"mcp_subscribe","description":"Replace resource subscriptions on this server. Empty uris stops listening. Check mcp_servers for updates.","parameters":{"type":"object","required":["server","uris"],"additionalProperties":false,"properties":{"server":{"type":"string"},"uris":{"type":"array","items":{"type":"string"}}}}},
        super::path_definition("mcp_task", "Get an MCP task's status and result.", &["server","task_id"]),
        super::path_definition("mcp_cancel_task", "Cancel an MCP task.", &["server","task_id"]),
        {"name":"mcp_result","description":"Read a retained MCP result by id (up to 16 KiB of text per page). Continue at next_offset (UTF-8 bytes).","parameters":{"type":"object","required":["id"],"additionalProperties":false,"properties":{"id":{"type":"string"},"offset":{"type":"integer","minimum":0},"bytes":{"type":"integer","minimum":1}}}},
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
            | "mcp_complete"
            | "mcp_subscribe"
            | "mcp_task"
            | "mcp_cancel_task"
            | "mcp_result"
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
struct Completion {
    server: String,
    kind: String,
    target: String,
    argument: String,
    value: String,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Subscription {
    server: String,
    uris: Vec<String>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Task {
    server: String,
    task_id: String,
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
            Ok(json!({"servers":client.servers(),"status":client.status()}))
        }
        "mcp_complete" => {
            let a: Completion = super::decode(args)?;
            let prompt = match a.kind.as_str() {
                "prompt" => true,
                "resource" => false,
                _ => return Err(io::Error::other("invalid completion target").into()),
            };
            Ok(client
                .complete(&a.server, prompt, a.target, a.argument, a.value)
                .await?)
        }
        "mcp_subscribe" => {
            let a: Subscription = super::decode(args.clone())?;
            approve(
                a.server.clone(),
                name.into(),
                args.as_object()
                    .ok_or_else(|| io::Error::other("expected object"))?,
            )
            .await?;
            Ok(client.subscribe(&a.server, a.uris).await?)
        }
        "mcp_task" | "mcp_cancel_task" => {
            let a: Task = super::decode(args.clone())?;
            let cancel = name == "mcp_cancel_task";
            if cancel {
                approve(
                    a.server.clone(),
                    name.into(),
                    args.as_object()
                        .ok_or_else(|| io::Error::other("expected object"))?,
                )
                .await?;
            }
            Ok(client.task(&a.server, a.task_id, cancel).await?)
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
            client.check_tool(&args.server, &args.tool)?;
            approve(args.server.clone(), args.tool.clone(), &args.arguments).await?;
            Ok(client.call(&args.server, args.tool, args.arguments).await?)
        }
        _ => Err(io::Error::new(io::ErrorKind::InvalidInput, "unknown MCP operation").into()),
    }
}
