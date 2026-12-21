//! Exchange a Z.ai business credential for a short-lived ZCode access token.
//!
//! The production origin is fixed; neither redirects nor response bodies are exposed
//! in errors. The caller owns the returned token and its local expiration time.
use crate::AuthError;
use reqwest::{Client, RequestBuilder, Url};
use serde::Deserialize;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const ORIGIN: &str = "https://api.z.ai/";
const MAX_RESPONSE: usize = 64 * 1024;
const KEY_NAME: &str = "zcode-api-key";

type Result<T> = std::result::Result<T, AuthError>;

pub(crate) struct Issued {
    pub token: String,
    pub expires_at: u64,
}

#[derive(Deserialize)]
struct Envelope<T> {
    code: serde_json::Value,
    data: T,
}

#[derive(Deserialize)]
struct Customer {
    organizations: Vec<Organization>,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Organization {
    organization_id: String,
    organization_name: Option<String>,
    projects: Vec<Project>,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Project {
    project_id: String,
    project_name: Option<String>,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ApiKey {
    api_key: String,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CreatedKey {
    api_key: String,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct AccessToken {
    access_token: String,
    token_type: String,
    expires_in: u64,
    expires_at: u64,
    enable: Option<bool>,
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
    if !matches!(envelope.code.as_i64(), Some(0 | 200))
        && !matches!(envelope.code.as_str(), Some("0" | "200"))
    {
        return Err(AuthError::Invalid);
    }
    Ok(envelope.data)
}

fn path(origin: &Url, segments: &[&str]) -> Result<Url> {
    let mut url = origin.clone();
    {
        let mut path = url.path_segments_mut().map_err(|_| AuthError::Invalid)?;
        path.clear();
        for segment in segments {
            // URL implementations normalize dot segments; never let an identifier
            // alter the route, even if the server returns a malicious value.
            if segment.is_empty() || *segment == "." || *segment == ".." {
                return Err(AuthError::Invalid);
            }
            path.push(segment);
        }
    }
    Ok(url)
}

/// Issue a ZCode token using the fixed Z.ai HTTPS origin.
pub(crate) async fn issue(business: &str) -> Result<Issued> {
    let origin = Url::parse(ORIGIN).map_err(|_| AuthError::Invalid)?;
    issue_at(&client()?, &origin, business).await
}

async fn issue_at(client: &Client, origin: &Url, business: &str) -> Result<Issued> {
    if business.is_empty() {
        return Err(AuthError::Invalid);
    }
    let customer: Customer = response(
        client
            .get(path(
                origin,
                &["api", "biz", "customer", "getCustomerInfo"],
            )?)
            .header(reqwest::header::AUTHORIZATION, business),
    )
    .await
    .map_err(|_| AuthError::ZaiStage("reading account projects"))?;
    let org = customer
        .organizations
        .iter()
        .find(|org| {
            org.organization_name
                .as_deref()
                .is_some_and(|s| s.contains("默认机构"))
        })
        .or_else(|| customer.organizations.first())
        .ok_or(AuthError::ZaiStage("selecting an organization"))?;
    let project = org
        .projects
        .iter()
        .find(|project| {
            project
                .project_name
                .as_deref()
                .is_some_and(|s| s.contains("默认项目"))
        })
        .or_else(|| org.projects.first())
        .ok_or(AuthError::ZaiStage("selecting a project"))?;
    let segments = [
        "api",
        "biz",
        "v1",
        "organization",
        &org.organization_id,
        "projects",
        &project.project_id,
        "api_keys",
    ];
    let keys_url = path(origin, &segments)?;
    let keys: Vec<serde_json::Value> = response(client.get(keys_url.clone()).bearer_auth(business))
        .await
        .map_err(|_| AuthError::ZaiStage("reading Coding Plan keys"))?;
    let key = if let Some(key) = keys
        .into_iter()
        .find(|key| key.get("name").and_then(|v| v.as_str()) == Some(KEY_NAME))
    {
        let key: ApiKey = serde_json::from_value(key)
            .map_err(|_| AuthError::ZaiStage("reading a Coding Plan key"))?;
        key.api_key
    } else {
        let created: CreatedKey = response(
            client
                .post(keys_url)
                .bearer_auth(business)
                .json(&serde_json::json!({"name": KEY_NAME, "usageScene": 1})),
        )
        .await
        .map_err(|_| AuthError::ZaiStage("creating a Coding Plan key"))?;
        created.api_key
    };
    let mut token_segments = segments.to_vec();
    token_segments.extend([key.as_str(), "access_tokens"]);
    let url = path(origin, &token_segments)?;
    let started = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|_| AuthError::Invalid)?
        .as_secs();
    let token: AccessToken = response(
        client
            .post(url)
            .bearer_auth(business)
            .json(&serde_json::json!({"clientType": "zcode", "clientVersion": "4.2.0"})),
    )
    .await
    .map_err(|_| AuthError::ZaiStage("issuing a project token"))?;
    if token.access_token.is_empty()
        || token.token_type != "Bearer"
        || token.expires_in == 0
        || token.expires_at == 0
        || token.enable == Some(false)
    {
        return Err(AuthError::Invalid);
    }
    let expires_at = started
        .checked_add(token.expires_in)
        .ok_or(AuthError::Invalid)?;
    Ok(Issued {
        token: token.access_token,
        expires_at,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{Router, extract::Request, routing::any};
    use std::sync::{Arc, Mutex};

    #[tokio::test]
    async fn exchanges_existing_and_new_keys() {
        for create in [false, true] {
            let requests = Arc::new(Mutex::new(Vec::new()));
            let captured = Arc::clone(&requests);
            let app = Router::new().fallback(any(move |request: Request| {
                let captured = Arc::clone(&captured);
                async move {
                    let (parts, body) = request.into_parts();
                    let body = axum::body::to_bytes(body, MAX_RESPONSE).await.unwrap();
                    let auth = parts.headers.get("authorization").unwrap().to_str().unwrap().to_owned();
                    let path = parts.uri.path().to_owned();
                    captured.lock().unwrap().push((path.clone(), auth, String::from_utf8(body.to_vec()).unwrap()));
                    let data = if path.ends_with("getCustomerInfo") {
                        serde_json::json!({"organizations":[{"organizationId":"wrong","projects":[]},{"organizationId":"org/one","organizationName":"默认机构","projects":[{"projectId":"wrong"},{"projectId":"p two","projectName":"默认项目"}]}]})
                    } else if path.ends_with("access_tokens") {
                        serde_json::json!({"accessToken":"short", "tokenType":"Bearer", "expiresIn":60, "expiresAt":1, "enable":true})
                    } else if parts.method == axum::http::Method::POST {
                        serde_json::json!({"apiKey":"key/one"})
                    } else if create {
                        serde_json::json!([])
                    } else {
                        serde_json::json!([{"apiKey":"key/one","name":"zcode-api-key"}])
                    };
                    serde_json::json!({"code":200,"data":data}).to_string()
                }
            }));
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let origin =
                Url::parse(&format!("http://{}/", listener.local_addr().unwrap())).unwrap();
            let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
            let before = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_secs();
            let issued = issue_at(&client().unwrap(), &origin, "business")
                .await
                .unwrap();
            let after = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_secs();
            assert_eq!(issued.token, "short");
            assert!((before + 60..=after + 60).contains(&issued.expires_at));
            let requests = requests.lock().unwrap();
            assert_eq!(requests.len(), if create { 4 } else { 3 });
            assert_eq!(requests[0].1, "business");
            assert!(requests[1..].iter().all(|r| r.1 == "Bearer business"));
            assert!(requests[1].0.contains("org%2Fone/projects/p%20two"));
            assert!(
                requests
                    .last()
                    .unwrap()
                    .0
                    .ends_with("key%2Fone/access_tokens")
            );
            let token_body: serde_json::Value =
                serde_json::from_str(&requests.last().unwrap().2).unwrap();
            assert_eq!(
                token_body,
                serde_json::json!({"clientType":"zcode","clientVersion":"4.2.0"})
            );
            if create {
                let body: serde_json::Value = serde_json::from_str(&requests[2].2).unwrap();
                assert_eq!(
                    body,
                    serde_json::json!({"name":"zcode-api-key","usageScene":1})
                );
            }
            server.abort();
        }
    }

    #[test]
    fn rejects_dot_segments() {
        let origin = Url::parse(ORIGIN).unwrap();
        assert!(path(&origin, &["api", ".."]).is_err());
        assert!(path(&origin, &["api", "."]).is_err());
    }
}
