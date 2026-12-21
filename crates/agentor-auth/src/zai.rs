//! Browser-based ZCode device sign-in. Dropping the login future cancels polling.
//!
//! The returned business token belongs to the caller. Production origins are fixed,
//! redirects are disabled, and provider response bodies are never included in errors.
use crate::AuthError;
use aws_lc_rs::rand::{SecureRandom, SystemRandom};
use reqwest::{Client, RequestBuilder, Url};
use serde::Deserialize;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::time::Instant;

const ZCODE: &str = "https://zcode.z.ai/";
const BUSINESS: &str = "https://api.z.ai/";
const MAX_RESPONSE: usize = 64 * 1024;
const MAX_LOGIN: Duration = Duration::from_secs(600);
type Result<T> = std::result::Result<T, AuthError>;

#[derive(Deserialize)]
struct Envelope<T> {
    #[serde(default)]
    code: Option<serde_json::Value>,
    #[serde(default)]
    success: Option<bool>,
    data: T,
}
#[derive(Deserialize)]
struct Init {
    flow_id: String,
    authorize_url: String,
    expires_at: u64,
    server_time: Option<u64>,
    poll_interval_sec: u64,
}
#[derive(Deserialize)]
struct Poll {
    status: String,
    zai: Option<Access>,
}
#[derive(Deserialize)]
struct Access {
    #[serde(alias = "accessToken")]
    access_token: String,
}

fn client() -> Result<Client> {
    Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(20))
        .build()
        .map_err(|_| AuthError::Network)
}

async fn response<T: serde::de::DeserializeOwned>(request: RequestBuilder) -> Result<T> {
    let mut response = request.send().await.map_err(|_| AuthError::Network)?;
    if !response.status().is_success() {
        return Err(AuthError::Invalid);
    }
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|_| AuthError::Network)? {
        if chunk.len() > MAX_RESPONSE.saturating_sub(body.len()) {
            return Err(AuthError::Invalid);
        }
        body.extend_from_slice(&chunk);
    }
    let envelope: Envelope<T> = serde_json::from_slice(&body).map_err(|_| AuthError::Invalid)?;
    if envelope.success == Some(false)
        || envelope.code.as_ref().is_some_and(|code| {
            !matches!(code.as_i64(), Some(0 | 200)) && !matches!(code.as_str(), Some("0" | "200"))
        })
    {
        return Err(AuthError::Invalid);
    }
    Ok(envelope.data)
}

fn authorize_url(value: &str) -> Result<()> {
    let url = Url::parse(value).map_err(|_| AuthError::Invalid)?;
    let host = url.host_str().ok_or(AuthError::Invalid)?;
    if url.scheme() != "https"
        || !(host == "z.ai" || host.ends_with(".z.ai"))
        || !url.username().is_empty()
        || url.password().is_some()
        || url.port().is_some()
    {
        return Err(AuthError::Invalid);
    }
    Ok(())
}

fn poll_url(origin: &Url, flow: &str) -> Result<Url> {
    if flow.is_empty() || flow == "." || flow == ".." {
        return Err(AuthError::Invalid);
    }
    let mut url = origin.clone();
    url.path_segments_mut()
        .map_err(|_| AuthError::Invalid)?
        .clear()
        .extend(["api", "v1", "oauth", "cli", "poll", flow]);
    Ok(url)
}

fn seconds(value: u64) -> u64 {
    if value >= 100_000_000_000 {
        value / 1000
    } else {
        value
    }
}

/// Opens the provider's authorization URL in the browser on explicit request.
pub async fn login() -> Result<String> {
    login_with_url(|url| {
        let _ = webbrowser::open(url);
    })
    .await
}

/// Supplies the unmodified, validated authorization URL to `ready` once. Dropping
/// the future cancels the in-flight request or polling; no background task remains.
pub async fn login_with_url(ready: impl FnOnce(&str)) -> Result<String> {
    let code = Url::parse(ZCODE).map_err(|_| AuthError::Invalid)?;
    let business = Url::parse(BUSINESS).map_err(|_| AuthError::Invalid)?;
    login_at(&client()?, &code, &business, ready).await
}

async fn login_at(
    client: &Client,
    code: &Url,
    business: &Url,
    ready: impl FnOnce(&str),
) -> Result<String> {
    let mut random = [0u8; 32];
    SystemRandom::new()
        .fill(&mut random)
        .map_err(|_| AuthError::Invalid)?;
    let token: String = random.iter().map(|b| format!("{b:02x}")).collect();
    let started = Instant::now();
    let init: Init = response(
        client
            .post(
                code.join("api/v1/oauth/cli/init")
                    .map_err(|_| AuthError::Invalid)?,
            )
            .bearer_auth(&token)
            .json(&serde_json::json!({"provider":"zai"})),
    )
    .await
    .map_err(|_| AuthError::ZaiStage("initializing browser authorization"))?;
    authorize_url(&init.authorize_url)
        .map_err(|_| AuthError::ZaiStage("validating the browser link"))?;
    let url = poll_url(code, &init.flow_id)?;
    let now = init.server_time.map(seconds).unwrap_or(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|_| AuthError::Invalid)?
            .as_secs(),
    );
    let remaining = seconds(init.expires_at)
        .checked_sub(now)
        .filter(|v| *v > 0)
        .ok_or(AuthError::Expired)?;
    let deadline = started + Duration::from_secs(remaining).min(MAX_LOGIN);
    if Instant::now() >= deadline {
        return Err(AuthError::Expired);
    }
    ready(&init.authorize_url);
    let interval = Duration::from_secs(init.poll_interval_sec.clamp(1, 60));
    let flow = async {
        loop {
            tokio::time::sleep(interval).await;
            let poll: Poll = response(client.get(url.clone()).bearer_auth(&token))
                .await
                .map_err(|_| AuthError::ZaiStage("waiting for browser authorization"))?;
            match poll.status.as_str() {
                "ready" => {
                    let access = poll
                        .zai
                        .filter(|v| !v.access_token.is_empty())
                        .ok_or(AuthError::ZaiStage("reading the signed-in account"))?;
                    let business: Access = response(
                        client
                            .post(
                                business
                                    .join("api/auth/z/login")
                                    .map_err(|_| AuthError::Invalid)?,
                            )
                            .json(&serde_json::json!({"token": access.access_token})),
                    )
                    .await
                    .map_err(|_| AuthError::ZaiStage("exchanging the account token"))?;
                    return if business.access_token.is_empty() {
                        Err(AuthError::ZaiStage("exchanging the account token"))
                    } else {
                        Ok(business.access_token)
                    };
                }
                "pending" | "waiting" => {}
                "expired" | "denied" | "cancelled" => return Err(AuthError::Denied),
                _ => return Err(AuthError::ZaiStage("waiting for browser authorization")),
            }
        }
    };
    tokio::time::timeout_at(deadline, flow)
        .await
        .map_err(|_| AuthError::Expired)?
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{Router, body::Body, extract::Request, http::Response, routing::any};
    use std::sync::{Arc, Mutex};

    #[test]
    fn validates_authorization_host_and_flow_path() {
        assert!(authorize_url("https://zcode.z.ai/auth?a=1").is_ok());
        for url in [
            "http://z.ai/",
            "https://z.ai.evil.test/",
            "https://user@z.ai/",
            "https://evil.test/",
        ] {
            assert!(authorize_url(url).is_err());
        }
        let url = poll_url(&Url::parse(ZCODE).unwrap(), "a/b").unwrap();
        assert!(url.path().ends_with("/a%2Fb"));
        assert!(poll_url(&Url::parse(ZCODE).unwrap(), "..").is_err());
    }

    #[tokio::test]
    async fn complete_flow_uses_same_bearer_and_exchanges_device_token() {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let seen = calls.clone();
        let app = Router::new().fallback(any(move |request: Request| {
            let seen = seen.clone();
            async move {
                let (parts, body) = request.into_parts();
                let body = axum::body::to_bytes(body, 4096).await.unwrap();
                let auth = parts.headers.get("authorization").and_then(|v| v.to_str().ok()).unwrap_or("").to_owned();
                let path = parts.uri.path().to_owned();
                seen.lock().unwrap().push((path.clone(), auth, body.to_vec()));
                let payload = match path.as_str() {
                    "/api/v1/oauth/cli/init" => r#"{"code":0,"data":{"flow_id":"abc","authorize_url":"https://zcode.z.ai/authorize?x=1","expires_at":2000000030,"server_time":2000000000,"poll_interval_sec":1}}"#,
                    "/api/v1/oauth/cli/poll/abc" => r#"{"code":0,"data":{"status":"ready","zai":{"access_token":"device"}}}"#,
                    _ => r#"{"code":0,"data":{"accessToken":"business"}}"#,
                };
                Response::new(Body::from(payload))
            }
        }));
        // Give the test enough time to perform one poll.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = Url::parse(&format!("http://{}/", listener.local_addr().unwrap())).unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let mut opened = String::new();
        let result = login_at(&client().unwrap(), &origin, &origin, |url| {
            opened = url.to_owned()
        })
        .await
        .unwrap();
        assert_eq!(result, "business");
        assert_eq!(opened, "https://zcode.z.ai/authorize?x=1");
        let calls = calls.lock().unwrap();
        assert_eq!(calls[0].0, "/api/v1/oauth/cli/init");
        assert_eq!(calls.len(), 3);
        assert_eq!(calls[0].1.len(), 71);
        assert_eq!(calls[0].1, calls[1].1);
        assert_eq!(calls[2].0, "/api/auth/z/login");
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&calls[2].2).unwrap()["token"],
            "device"
        );
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&calls[0].2).unwrap()["provider"],
            "zai"
        );
        server.abort();
    }
}
