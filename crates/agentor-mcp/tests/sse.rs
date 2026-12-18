use agentor_mcp::{McpClient, McpConfig, McpError};
use axum::{
    Json, Router,
    http::StatusCode,
    response::{Sse, sse::Event},
    routing::{get, post},
};
use futures_util::stream;
use serde_json::{Value, json};
use std::{convert::Infallible, time::Duration};

#[tokio::test]
async fn legacy_sse_uses_announced_same_origin_endpoint_only()
-> Result<(), Box<dyn std::error::Error>> {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let (tx, _) = tokio::sync::broadcast::channel::<Value>(8);
    let replies = tx.clone();
    let app=Router::new().route("/sse",get(move ||async move{
        let rx=tx.subscribe();
        Sse::new(stream::unfold((true,rx),|(first,mut rx)|async move{
            let event=if first{Event::default().event("endpoint").data("/send?session=abc")}else{Event::default().data(rx.recv().await.ok()?.to_string())};
            Some((Ok::<_,Infallible>(event),(false,rx)))
        }))
    })).route("/bad",get(||async{Sse::new(stream::iter([Ok::<_,Infallible>(Event::default().event("endpoint").data("https://example.org/send"))]))}))
    .route("/send",post(move |uri:axum::http::Uri,Json(req):Json<Value>|async move{
        assert_eq!(uri.query(),Some("session=abc"));
        let result=match req["method"].as_str(){
            Some("initialize")=>json!({"protocolVersion":"2025-06-18","capabilities":{"tools":{}},"serverInfo":{"name":"legacy","version":"1"}}),
            Some("tools/list")=>json!({"tools":[{"name":"test","inputSchema":{"type":"object"}}]}),
            Some("notifications/initialized")=>return StatusCode::ACCEPTED,
            _=>return StatusCode::BAD_REQUEST,
        };
        let _=replies.send(json!({"jsonrpc":"2.0","id":req["id"],"result":result}));
        StatusCode::ACCEPTED
    }));
    let worker = tokio::spawn(async move { axum::serve(listener, app).await });
    let config = McpConfig::from_toml(&format!(
        "[servers.legacy]\ntransport='sse'\nurl='http://{addr}/sse'\n[servers.bad]\ntransport='sse'\nurl='http://{addr}/bad'"
    ))?;
    let mut client = McpClient::new(&std::env::current_dir()?, config);
    assert!(matches!(
        client.tools("bad", None).await,
        Err(McpError::Connect)
    ));
    let page = tokio::time::timeout(Duration::from_secs(5), client.tools("legacy", None)).await??;
    assert_eq!(page["tools"][0]["name"], "test");
    worker.abort();
    Ok(())
}
