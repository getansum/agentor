use agentor_mcp::{McpClient, McpConfig};
use axum::{
    Json, Router,
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::post,
};
use serde_json::{Value, json};

async fn server(Json(request): Json<Value>) -> Response {
    let result = match request["method"].as_str() {
        Some("initialize") => json!({
            "protocolVersion":request["params"]["protocolVersion"],
            "capabilities":{"tools":{}},"serverInfo":{"name":"fixture","version":"1"}
        }),
        Some("notifications/initialized") => return StatusCode::ACCEPTED.into_response(),
        Some("tools/call") if request["params"]["name"] == "async" => {
            json!({"resultType":"task","taskId":"task-1","status":"working","createdAt":"2025-11-25T10:30:00Z","lastUpdatedAt":"2025-11-25T10:40:00Z","ttlMs":60000})
        }
        Some("tasks/get") if request["params"]["taskId"] == "task-1" => {
            json!({"taskId":"task-1","status":"completed","createdAt":"2025-11-25T10:30:00Z","lastUpdatedAt":"2025-11-25T10:40:00Z","ttlMs":60000,"result":{"content":[{"type":"text","text":"complete"}]}})
        }
        Some("completion/complete") => json!({"completion":{"values":["alpha"]}}),
        Some("tools/list") if request["params"]["cursor"] == "giant" => {
            json!({"tools":[{"name":"giant","description":"x".repeat(100_000),"inputSchema":{"type":"object"}}]})
        }
        Some("tools/call") if request["params"]["name"] == "follow" => {
            let params = &request["params"];
            if params["requestState"] == "opaque" {
                let answers = &params["inputResponses"];
                assert_eq!(answers["form"]["action"], "decline");
                assert!(
                    answers["workspace"]["roots"][0]["uri"]
                        .as_str()
                        .is_some_and(|uri| uri.starts_with("file:"))
                );
                json!({"content":[{"type":"text","text":"done"}]})
            } else {
                json!({"resultType":"input_required","requestState":"opaque","inputRequests":{
                    "workspace":{"method":"roots/list"},
                    "form":{"method":"elicitation/create","params":{"message":"Name?","requestedSchema":{"type":"object","properties":{"name":{"type":"string"}}}}}
                }})
            }
        }
        Some("tools/list") if request["params"]["cursor"] == "large" => json!({
            "tools": (["first", "second"].map(|name| json!({"name":name,"description":"x".repeat(40000),"inputSchema":{"type":"object"}}))),
            "nextCursor":"remote-next"
        }),
        Some("tools/list") => json!({"tools":[{
            "name":"echo","inputSchema":{"type":"object","properties":{"text":{"type":"string"}}}
        }]}),
        Some("tools/call") if request["params"]["name"] == "echo" => json!({
            "content":[{"type":"text","text":request["params"]["arguments"]["text"]}]
        }),
        _ => return StatusCode::BAD_REQUEST.into_response(),
    };
    Json(json!({"jsonrpc":"2.0","id":request["id"],"result":result})).into_response()
}

#[tokio::test]
async fn discovers_and_calls_a_tool_over_streamable_http() -> Result<(), Box<dyn std::error::Error>>
{
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let address = listener.local_addr()?;
    let worker = tokio::spawn(async move {
        axum::serve(listener, Router::new().route("/mcp", post(server))).await
    });
    let config = McpConfig::from_toml(&format!(
        "[servers.test]\ntransport = 'streamable-http'\nurl = 'http://{address}/mcp'"
    ))?;
    let mut client = McpClient::new(&std::env::current_dir()?, config);
    let tools = client.tools("test", None).await?;
    assert_eq!(tools["tools"][0]["name"], "echo");
    let first = client.tools("test", Some("large".into())).await?;
    assert_eq!(first["tools"][0]["name"], "first");
    assert!(first.to_string().len() <= 65536);
    let second = client
        .tools(
            "test",
            Some(
                first["next_cursor"]
                    .as_str()
                    .ok_or("missing cursor")?
                    .into(),
            ),
        )
        .await?;
    assert_eq!(second["tools"][0]["name"], "second");
    assert_eq!(second["next_cursor"], "remote-next");
    let arguments = serde_json::from_value(json!({"text":"round trip"}))?;
    let result = client.call("test", "echo".into(), arguments).await?;
    assert_eq!(result["content"][0]["text"], "round trip");
    let task = client
        .call("test", "async".into(), Default::default())
        .await?;
    assert_eq!(task["taskId"], "task-1");
    let finished = client.task("test", "task-1".into(), false).await?;
    assert_eq!(finished["result"]["content"][0]["text"], "complete");
    let suggestions = client
        .complete("test", true, "prompt".into(), "name".into(), "a".into())
        .await?;
    assert_eq!(suggestions["values"][0], "alpha");
    let large = "Привет".repeat(20_000);
    let result = client
        .call(
            "test",
            "echo".into(),
            serde_json::from_value(json!({"text":large}))?,
        )
        .await?;
    assert_eq!(result["content"][0]["text"], large);
    assert_eq!(
        client.tools("test", Some("giant".into())).await?["tools"][0]["name"],
        "giant"
    );
    assert_eq!(
        client
            .call("test", "follow".into(), Default::default())
            .await?["content"][0]["text"],
        "done"
    );
    assert_eq!(client.manage("tools test").await?[0]["tool"], "echo");
    client.manage("deny test echo").await?;
    assert_eq!(client.manage("tools test").await?, json!([]));
    assert!(matches!(
        client.call("test", "echo".into(), Default::default()).await,
        Err(agentor_mcp::McpError::Disabled)
    ));
    client.manage("allow test echo").await?;
    client.manage("disable test").await?;
    assert!(matches!(
        client.tools("test", None).await,
        Err(agentor_mcp::McpError::Disabled)
    ));
    client.manage("enable test").await?;
    assert_eq!(
        client.manage("reconnect test").await?[0]["state"],
        "connected"
    );
    client.disconnect();
    worker.abort();
    Ok(())
}
