//! ChatGPT delegated access. The issuer, resource and redirect host are not configurable.
use crate::{AuthError, Credential, account::now};
use axum::{
    Router,
    http::{StatusCode, Uri},
    routing::get,
};
use oauth2::{CsrfToken, PkceCodeChallenge};
use reqwest::{Client, Url};
use serde::{Deserialize, Serialize};
use std::time::Duration;

pub const RESOURCE: &str = "https://api.openai.com/v1";
const ISSUER: &str = "https://auth.openai.com";
const SHARING: &str = "chatgpt.tokens.use.direct";

type Result<T> = std::result::Result<T, AuthError>;

pub(crate) fn validate_resource(resource: &str) -> Result<()> {
    if resource != RESOURCE {
        return Err(AuthError::Invalid);
    }
    Ok(())
}

#[derive(Serialize, Deserialize, Clone)]
pub(crate) struct Refresh {
    client: String,
    refresh: String,
    expires: u64,
}

impl Refresh {
    pub(crate) fn is_due(&self, access: &str, rejected: Option<&str>) -> bool {
        self.expires <= now() + 90 || rejected == Some(access)
    }

    pub(crate) async fn rotate(&mut self) -> Result<String> {
        let response = exchange(&[
            ("grant_type", "refresh_token"),
            ("client_id", &self.client),
            ("refresh_token", &self.refresh),
            ("resource", RESOURCE),
        ])
        .await?;
        if let Some(next) = response.refresh_token {
            self.refresh = next;
        }
        self.expires = now().saturating_add(response.expires_in.unwrap_or(3600));
        Ok(response.access_token)
    }

    pub(crate) async fn revoke(&self) -> Result<bool> {
        Ok(client()?
            .post(format!("{ISSUER}/api/accounts/oauth/revoke"))
            .timeout(Duration::from_secs(5))
            .form(&[
                ("token", self.refresh.as_str()),
                ("token_type_hint", "refresh_token"),
                ("client_id", &self.client),
            ])
            .send()
            .await
            .is_ok_and(|response| response.status().is_success()))
    }
}

fn client() -> Result<Client> {
    Client::builder()
        .user_agent(concat!("Agentor/", env!("CARGO_PKG_VERSION")))
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(20))
        .build()
        .map_err(|_| AuthError::Network)
}
#[derive(Deserialize)]
struct Tokens {
    access_token: String,
    refresh_token: Option<String>,
    expires_in: Option<u64>,
    scope: Option<String>,
    id_token: Option<String>,
}
async fn rejection(mut response: reqwest::Response, refresh: bool) -> AuthError {
    let status = response.status().as_u16();
    // Never display arbitrary response text: an issuer may echo credentials.
    let mut body = Vec::new();
    while let Ok(Some(chunk)) = response.chunk().await {
        if body.len() + chunk.len() > 16384 {
            return AuthError::Exchange(status);
        }
        body.extend_from_slice(&chunk);
    }
    let data = serde_json::from_slice::<serde_json::Value>(&body).unwrap_or_default();
    let code = data["error"]["code"]
        .as_str()
        .or_else(|| data["error"].as_str());
    match (status, code) {
        (403, Some("unsupported_country_region_territory")) => AuthError::Region,
        (_, Some("invalid_grant")) if refresh => AuthError::Expired,
        _ => AuthError::Exchange(status),
    }
}

async fn exchange(params: &[(&str, &str)]) -> Result<Tokens> {
    let response = client()?
        .post(format!("{ISSUER}/api/accounts/oauth/token"))
        .form(params)
        .send()
        .await
        .map_err(|_| AuthError::Network)?;
    if response.status().is_server_error() || response.status().as_u16() == 429 {
        return Err(AuthError::Network);
    }
    if !response.status().is_success() {
        return Err(rejection(
            response,
            params.first() == Some(&("grant_type", "refresh_token")),
        )
        .await);
    }
    let tokens = response
        .json::<Tokens>()
        .await
        .map_err(|_| AuthError::Invalid)?;
    if tokens.access_token.is_empty() {
        return Err(AuthError::Invalid);
    }
    Ok(tokens)
}

#[derive(Deserialize)]
struct Claims {
    nonce: String,
    sub: String,
}
async fn verify(token: &str, id: &str, nonce: &str) -> Result<()> {
    use jsonwebtoken::{Algorithm, DecodingKey, Validation, decode, decode_header, jwk::JwkSet};
    let kid = decode_header(token)
        .map_err(|_| AuthError::Invalid)?
        .kid
        .ok_or(AuthError::Invalid)?;
    let set = client()?
        .get(format!("{ISSUER}/.well-known/jwks.json"))
        .send()
        .await
        .map_err(|_| AuthError::Network)?
        .json::<JwkSet>()
        .await
        .map_err(|_| AuthError::Invalid)?;
    let key = DecodingKey::from_jwk(set.find(&kid).ok_or(AuthError::Invalid)?)
        .map_err(|_| AuthError::Invalid)?;
    let mut rules = Validation::new(Algorithm::RS256);
    rules.set_issuer(&[ISSUER]);
    rules.set_audience(&[id]);
    rules.set_required_spec_claims(&["exp", "iss", "aud", "sub"]);
    let claims = decode::<Claims>(token, &key, &rules)
        .map_err(|_| AuthError::Invalid)?
        .claims;
    if claims.nonce != nonce || claims.sub.trim().is_empty() {
        return Err(AuthError::Invalid);
    }
    Ok(())
}

fn callback(uri: &Uri, state: &str) -> Result<(String, String)> {
    let mut fields = std::collections::HashMap::new();
    for (k, v) in reqwest::Url::parse(&format!("http://127.0.0.1{uri}"))
        .map_err(|_| AuthError::Invalid)?
        .query_pairs()
    {
        if fields.insert(k.into_owned(), v.into_owned()).is_some() {
            return Err(AuthError::Invalid);
        }
    }
    if fields.get("state").map(String::as_str) != Some(state) {
        return Err(AuthError::Invalid);
    }
    if fields.contains_key("error") {
        return Err(AuthError::Denied);
    }
    let mut take = |name: &str| {
        fields
            .remove(name)
            .filter(|s| !s.is_empty())
            .ok_or(AuthError::Invalid)
    };
    Ok((
        take("code")?,
        take("client_id").map_err(|_| AuthError::MissingClient)?,
    ))
}

#[test]
fn callback_requires_matching_unique_state_and_issued_client()
-> std::result::Result<(), axum::http::uri::InvalidUri> {
    for query in [
        "state=b&code=c&client_id=i",
        "state=a&state=b&code=c&client_id=i",
        "state=a&code=c",
        "state=a&error=denied",
    ] {
        assert!(callback(&format!("/auth/callback?{query}").parse()?, "a").is_err());
    }
    assert!(
        matches!(callback(&"/auth/callback?state=a&code=c&client_id=i".parse()?,"a"),Ok((code,id)) if code=="c"&&id=="i")
    );
    Ok(())
}

/// Starts only on explicit operator request. Dropping the future closes the listener.
pub async fn login(host: &str) -> Result<Credential> {
    login_with_url(host, |url| {
        let _ = webbrowser::open(url);
    })
    .await
}

/// Provides the authorization URL while its local callback listener is active.
pub async fn login_with_url(host: &str, ready: impl FnOnce(&str)) -> Result<Credential> {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .map_err(|_| AuthError::Browser)?;
    let redirect = format!(
        "http://{}/auth/callback",
        listener.local_addr().map_err(|_| AuthError::Browser)?
    );
    let state = CsrfToken::new_random();
    let nonce = CsrfToken::new_random();
    let (challenge, verifier) = PkceCodeChallenge::new_random_sha256();
    let mut url =
        Url::parse(&format!("{ISSUER}/api/accounts/authorize")).map_err(|_| AuthError::Invalid)?;
    url.query_pairs_mut().extend_pairs([
        ("client_id", "dynamic_agent_client"),
        ("agent_name_hint", "Agentor"),
        ("ext_agent_host_id", host),
        ("response_type", "code"),
        ("redirect_uri", &redirect),
        (
            "scope",
            &format!("openid profile email offline_access resource.invoke {SHARING}"),
        ),
        ("resource", RESOURCE),
        ("state", state.secret()),
        ("nonce", nonce.secret()),
        ("code_challenge_method", "S256"),
        ("code_challenge", challenge.as_str()),
    ]);
    let (tx, mut rx) = tokio::sync::mpsc::channel(1);
    let app = Router::new().route(
        "/auth/callback",
        get(move |uri: Uri| {
            let result = callback(&uri, state.secret());
            let tx = tx.clone();
            async move {
                if matches!(result, Err(AuthError::Invalid)) {
                    return (StatusCode::BAD_REQUEST, "Invalid sign-in callback");
                }
                let _ = tx.try_send(result);
                (StatusCode::OK, "Return to Agentor to finish signing in.")
            }
        }),
    );
    ready(url.as_str());
    let (code, id) = tokio::select! {
        _=axum::serve(listener,app)=>return Err(AuthError::Browser),
        result=rx.recv()=>result.ok_or(AuthError::Browser)??,
        _=tokio::time::sleep(Duration::from_secs(300))=>return Err(AuthError::Denied),
    };
    let tokens = exchange(&[
        ("grant_type", "authorization_code"),
        ("client_id", &id),
        ("code", &code),
        ("code_verifier", verifier.secret()),
        ("redirect_uri", &redirect),
        ("resource", RESOURCE),
    ])
    .await?;
    if !tokens
        .scope
        .as_deref()
        .is_some_and(|s| s.split_whitespace().any(|v| v == SHARING))
    {
        return Err(AuthError::Grant);
    }
    verify(
        tokens.id_token.as_deref().ok_or(AuthError::Identity)?,
        &id,
        nonce.secret(),
    )
    .await
    .map_err(|error| match error {
        AuthError::Invalid => AuthError::Identity,
        other => other,
    })?;
    Ok(Credential::chatgpt(
        tokens.access_token,
        Refresh {
            client: id,
            refresh: tokens.refresh_token.ok_or(AuthError::Grant)?,
            expires: now().saturating_add(tokens.expires_in.unwrap_or(3600)),
        },
    ))
}
