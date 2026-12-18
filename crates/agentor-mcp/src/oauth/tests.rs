use super::*;
use axum::{Json, routing::post};
use serde_json::{Value, json};
use std::time::Duration;
use tokio::time::timeout;

#[tokio::test]
async fn mcp_oauth_discovery_pkce_callback_and_refresh()
-> std::result::Result<(), Box<dyn std::error::Error>> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let base = format!("http://{}", listener.local_addr()?);
    let resource = format!("{base}/mcp");
    let metadata = json!({
        "issuer": base, "registration_endpoint":format!("{base}/register"),
        "authorization_endpoint":format!("{base}/authorize"), "token_endpoint":format!("{base}/token"),
        "code_challenge_methods_supported":["S256"], "response_types_supported":["code"],
        "authorization_response_iss_parameter_supported":true
    });
    let protected = json!({"resource":resource,"authorization_servers":[base],"scopes_supported":["design:read"]});
    let app = Router::new()
        .route("/.well-known/oauth-protected-resource/mcp", get(move || async move { Json(protected) }))
        .route("/.well-known/oauth-authorization-server", get(move || async move { Json(metadata) }))
        .route("/register", post(|Json(body): Json<Value>| async move {
            assert_eq!(body["client_name"], "Agentor");
            assert_eq!(body["scope"], "design:read");
            Json(json!({"client_id":"fixture", "client_secret":"example", "redirect_uris":body["redirect_uris"]}))
        }))
        .route("/token", post(|body: String| async move {
            let refresh = body.contains("grant_type=refresh_token");
            if refresh { assert!(body.contains("refresh_token=renew")); }
            else { assert!(body.contains("code_verifier=") && body.contains("code=accepted")); }
            Json(json!({"access_token":if refresh {"second"} else {"first"},"token_type":"Bearer","expires_in":3600,"refresh_token":"renew"}))
        }));
    let worker = tokio::spawn(async move { axum::serve(listener, app).await });
    let browser = |login: String| {
        let base = base.clone();
        async move {
            let login = Url::parse(&login).map_err(|_| OAuthError::Browser)?;
            let params = login
                .query_pairs()
                .collect::<std::collections::HashMap<_, _>>();
            assert_eq!(params["code_challenge_method"], "S256");
            assert!(params["redirect_uri"].ends_with("/callback"));
            let client = reqwest::Client::new();
            let bad = client
                .get(format!("{}?state=wrong&code=bogus", params["redirect_uri"]))
                .send()
                .await
                .map_err(|_| OAuthError::Callback)?;
            assert_eq!(bad.status(), StatusCode::BAD_REQUEST);
            let mut redirect =
                Url::parse(&params["redirect_uri"]).map_err(|_| OAuthError::Callback)?;
            redirect
                .query_pairs_mut()
                .append_pair("state", &params["state"])
                .append_pair("iss", &base)
                .append_pair("code", "accepted");
            let response = client
                .get(redirect)
                .send()
                .await
                .map_err(|_| OAuthError::Callback)?;
            assert_eq!(response.status(), StatusCode::OK);
            Ok(())
        }
    };
    let public = timeout(
        Duration::from_secs(10),
        authorize(&resource, Some("public-fixture"), &browser),
    )
    .await??;
    assert_eq!(public.credentials.client_id, "public-fixture");
    assert!(public.client_secret.is_none());
    let record = timeout(Duration::from_secs(10), authorize(&resource, None, browser)).await??;
    assert_eq!(record.client_secret.as_deref(), Some("example"));
    let mut manager = discover(&resource).await?;
    let store = InMemoryCredentialStore::new();
    store.save(record.credentials).await?;
    manager.set_credential_store(store);
    assert!(manager.initialize_from_store().await?);
    assert_eq!(manager.get_access_token().await?, "first");
    manager.refresh_token().await?;
    assert_eq!(manager.get_access_token().await?, "second");
    worker.abort();
    Ok(())
}
