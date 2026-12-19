//! ChatGPT delegated access. The issuer, resource and redirect host are not configurable.
use crate::{StorageError, Vault, yandex};
use axum::{
    Router,
    http::{StatusCode, Uri},
    routing::get,
};
use oauth2::{CsrfToken, PkceCodeChallenge};
use reqwest::{Client, Url};
use serde::{Deserialize, Serialize};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub const RESOURCE: &str = "https://api.openai.com/v1";
const ISSUER: &str = "https://auth.openai.com";
const SHARING: &str = "chatgpt.tokens.use.direct";

#[derive(Debug, thiserror::Error)]
pub enum AuthError {
    #[error(transparent)]
    Storage(#[from] StorageError),
    #[error("Unable to open browser or receive the local callback")]
    Browser,
    #[error("Sign-in timed out or was declined")]
    Denied,
    #[error("ChatGPT did not grant subscription access to Agentor")]
    Grant,
    #[error("OpenAI rejected the token exchange (HTTP {0}). Sign-in was not saved.")]
    Exchange(u16),
    #[error(
        "OpenAI rejected the network region (HTTP 403: unsupported_country_region_territory). Check the network settings used by the terminal."
    )]
    Region,
    #[error("ChatGPT did not return a client ID. Sign-in was not saved.")]
    MissingClient,
    #[error("OpenAI identity verification failed. Sign-in was not saved.")]
    Identity,
    #[error("Invalid OpenAI identity or authorization response")]
    Invalid,
    #[error("Sign-in expired or revoked; run agentor auth login again")]
    Expired,
    #[error("Could not reach the authorization service")]
    Network,
    #[error("Yandex Cloud CLI is not available. Install yc and run agentor auth login yandex.")]
    YandexCli,
    #[error(
        "Yandex Cloud sign-in timed out. Complete it in the browser or run agentor auth login yandex."
    )]
    YandexSignIn,
    #[error("Yandex Cloud session expired. Run agentor auth login yandex.")]
    YandexExpired,
}
type Result<T> = std::result::Result<T, AuthError>;

#[derive(Serialize, Deserialize, Clone)]
pub struct Credential {
    access: String,
    oauth: Option<Refresh>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    yandex: Option<YandexRefresh>,
}
#[derive(Serialize, Deserialize, Clone)]
struct Refresh {
    client: String,
    refresh: String,
    expires: u64,
}
#[derive(Serialize, Deserialize, Clone)]
struct YandexRefresh {
    profile: Option<String>,
    expires: u64,
}

impl Credential {
    pub fn key(access: String) -> Self {
        Self {
            access,
            oauth: None,
            yandex: None,
        }
    }
    pub fn yandex_cli(access: String, profile: Option<String>, expires: u64) -> Self {
        Self {
            access,
            oauth: None,
            yandex: Some(YandexRefresh { profile, expires }),
        }
    }
    pub fn access(&self) -> &str {
        &self.access
    }
    pub fn subscription(&self) -> bool {
        self.oauth.is_some()
    }

    pub fn yandex(&self) -> bool {
        self.yandex.is_some()
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    ChatGpt,
    Yandex,
    Key,
}

#[derive(Clone)]
pub struct Account {
    kind: Kind,
    vault: Vault,
    resource: String,
}
impl Account {
    pub fn subscription(&self) -> bool {
        self.kind == Kind::ChatGpt
    }
    pub fn yandex(&self) -> bool {
        self.kind == Kind::Yandex
    }
    pub fn resource(&self) -> &str {
        &self.resource
    }
    pub fn new(id: &str, resource: &str) -> Result<Self> {
        let kind = if id.starts_with("chatgpt:") {
            Kind::ChatGpt
        } else if id.starts_with("yandex:") {
            Kind::Yandex
        } else {
            Kind::Key
        };
        Ok(Self {
            kind,
            vault: Vault::new("agentor.models.v1", &format!("models:{id}"), resource)?,
            resource: resource.into(),
        })
    }
    pub fn new_id() -> String {
        uuid::Uuid::new_v4().to_string()
    }
    pub fn exists(&self) -> Result<bool> {
        Ok(self.vault.exists()?)
    }
    pub async fn save(&self, value: Credential) -> Result<()> {
        if self.kind == Kind::ChatGpt && (self.resource != RESOURCE || !value.subscription()) {
            return Err(AuthError::Invalid);
        }
        if self.kind == Kind::Yandex && !value.yandex() {
            return Err(AuthError::Invalid);
        }
        if self.kind == Kind::Key && (value.subscription() || value.yandex()) {
            return Err(AuthError::Invalid);
        }
        let _guard = self.vault.lock().await?;
        self.vault.write(value.clone()).await?;
        if self.vault.read::<Credential>().await?.access != value.access {
            return Err(AuthError::Invalid);
        }
        Ok(())
    }
    async fn locked(&self) -> Result<std::fs::File> {
        tokio::time::timeout(Duration::from_secs(25), async {
            loop {
                match self.vault.lock().await {
                    Ok(file) => return Ok(file),
                    Err(StorageError::Busy) => tokio::time::sleep(Duration::from_millis(80)).await,
                    Err(e) => return Err(e.into()),
                }
            }
        })
        .await
        .map_err(|_| StorageError::Busy)?
    }
    /// Re-read under the interprocess lock; another worker may have rotated already.
    pub async fn token(&self, rejected: Option<&str>) -> Result<String> {
        let _guard = self.locked().await?;
        if !self.exists()? {
            return Err(if self.kind == Kind::Yandex {
                AuthError::YandexExpired
            } else {
                AuthError::Expired
            });
        }
        let mut record = self.vault.read::<Credential>().await?;
        if self.kind == Kind::Yandex {
            let refresh = record.yandex.as_mut().ok_or(AuthError::Invalid)?;
            if refresh.expires > now() + 90 && rejected != Some(record.access.as_str()) {
                return Ok(record.access);
            }
            let token = yandex::token(refresh.profile.as_deref(), false).await?;
            refresh.expires = now().saturating_add(yandex::TOKEN_TTL_SECONDS);
            record.access = token;
            self.vault.write(record.clone()).await?;
            return Ok(record.access);
        }
        let Some(ref mut oauth) = record.oauth else {
            return if rejected.is_some() {
                Err(AuthError::Expired)
            } else {
                Ok(record.access)
            };
        };
        if self.resource != RESOURCE {
            return Err(AuthError::Invalid);
        }
        if oauth.expires > now() + 90 && rejected != Some(record.access.as_str()) {
            return Ok(record.access);
        }
        // Once rotation starts, finish saving even if the requesting turn is cancelled.
        let vault = self.vault.clone();
        tokio::spawn(async move {
            let _lock = _guard;
            let oauth = record.oauth.as_mut().ok_or(AuthError::Invalid)?;
            let response = exchange(&[
                ("grant_type", "refresh_token"),
                ("client_id", &oauth.client),
                ("refresh_token", &oauth.refresh),
                ("resource", RESOURCE),
            ])
            .await?;
            if let Some(next) = response.refresh_token {
                oauth.refresh = next;
            }
            oauth.expires = now().saturating_add(response.expires_in.unwrap_or(3600));
            record.access = response.access_token;
            vault.write(record.clone()).await?;
            Ok(record.access)
        })
        .await
        .map_err(|_| AuthError::Network)?
    }
    /// Always remove local access. False indicates remote revocation could not be confirmed.
    pub async fn logout(self) -> Result<bool> {
        let guard = self.locked().await?;
        let mut revoked = true;
        if self.exists()?
            && let Some(oauth) = self.vault.read::<Credential>().await?.oauth
        {
            revoked = client()?
                .post(format!("{ISSUER}/api/accounts/oauth/revoke"))
                .timeout(Duration::from_secs(5))
                .form(&[
                    ("token", oauth.refresh.as_str()),
                    ("token_type_hint", "refresh_token"),
                    ("client_id", &oauth.client),
                ])
                .send()
                .await
                .is_ok_and(|r| r.status().is_success());
        }
        self.vault.remove_locked(guard).await?;
        Ok(revoked)
    }
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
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

#[test]
fn legacy_credentials_without_yandex_fields_still_load() {
    let credential: Credential =
        serde_json::from_str(r#"{"access":"fixture","oauth":null}"#).unwrap();
    assert_eq!(credential.access(), "fixture");
    assert!(!credential.yandex());
    assert!(!credential.subscription());
}

/// Starts only on explicit operator request. Dropping the future closes the listener.
pub async fn login(host: &str) -> Result<Credential> {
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
                (StatusCode::OK, "Return to Agentor. Sign-in is complete only when the terminal confirms it was saved.")
            }
        }),
    );
    webbrowser::open(url.as_str()).map_err(|_| AuthError::Browser)?;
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
    Ok(Credential {
        access: tokens.access_token,
        oauth: Some(Refresh {
            client: id,
            refresh: tokens.refresh_token.ok_or(AuthError::Grant)?,
            expires: now().saturating_add(tokens.expires_in.unwrap_or(3600)),
        }),
        yandex: None,
    })
}
