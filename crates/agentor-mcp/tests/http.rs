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
    let arguments = serde_json::from_value(json!({"text":"round trip"}))?;
    let result = client.call("test", "echo".into(), arguments).await?;
    assert_eq!(result["content"][0]["text"], "round trip");
    client.disconnect();
    worker.abort();
    Ok(())
}
