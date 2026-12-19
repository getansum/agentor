//! Interactive OAuth is explicitly initiated by the operator, never a model call.
use std::sync::Arc;

use axum::{
    Router,
    http::{StatusCode, Uri},
    routing::get,
};
use rmcp::transport::auth::{
    AuthError, AuthorizationCallback, AuthorizationManager, CredentialStore,
    InMemoryCredentialStore, OAuthClientConfig,
};
use thiserror::Error;
use tokio::{net::TcpListener, sync::mpsc};
use url::Url;

use crate::{
    McpConfig,
    config::Server,
    vault::{Record, RefreshStore, Vault},
};

#[cfg(test)]
mod tests;

#[derive(Debug, Error)]
pub enum OAuthError {
    #[error("unknown MCP server")]
    Unknown,
    #[error("OAuth needs a Streamable HTTP server with HTTPS and no bearer_token_env")]
    Unsupported,
    #[error("OAuth discovery failed; check the server URL and its protected resource metadata")]
    Discovery,
    #[error(
        "OAuth dynamic client registration was rejected (HTTP 403); the provider may require client approval"
    )]
    Forbidden,
    #[error("OAuth dynamic client registration failed or is unsupported")]
    Registration,
    #[error("could not open the default browser for OAuth")]
    Browser,
    #[error("could not receive a valid OAuth response on the loopback callback")]
    Callback,
    #[error("authorization declined")]
    Denied,
    #[error("OAuth code exchange failed; verify the provider and try signing in again")]
    Exchange,
    #[error("MCP sign-in required; run agentor mcp auth SERVER")]
    Required,
    #[error(
        "could not access encrypted MCP credentials; check profile permissions or sign in again"
    )]
    Storage,
    #[error("another process is updating these MCP credentials")]
    Busy,
}

type Result<T> = std::result::Result<T, OAuthError>;

impl McpConfig {
    fn oauth_url(&self, server: &str) -> Result<&str> {
        match self.server(server).ok_or(OAuthError::Unknown)? {
            Server::StreamableHttp {
                url,
                bearer_token_env: None,
                ..
            } if url.starts_with("https://") => Ok(url),
            _ => Err(OAuthError::Unsupported),
        }
    }

    /// Reports local credential presence only, without opening the keyring or using the network.
    pub fn auth_status(&self, server: &str) -> Result<&'static str> {
        match self.server(server).ok_or(OAuthError::Unknown)? {
            Server::Stdio { .. } => Ok("stdio"),
            Server::Sse { .. } => Ok("HTTP+SSE"),
            Server::StreamableHttp {
                bearer_token_env: Some(_),
                ..
            } => Ok("bearer env"),
            Server::StreamableHttp { url, oauth, .. } => {
                if url.starts_with("https://") && Vault::new(server, url)?.exists()? {
                    Ok("OAuth saved")
                } else if *oauth {
                    Ok("needs sign-in")
                } else {
                    Ok("HTTP")
                }
            }
        }
    }

    /// Launch the browser only after successful discovery and registration. A cancelled
    /// or failed sign-in leaves any existing credentials intact.
    pub async fn login(&self, server: &str) -> Result<()> {
        let url = self.oauth_url(server)?;
        let vault = Vault::new(server, url)?;
        let _guard = vault.lock().await?;
        let client_id = match self.server(server) {
            Some(Server::StreamableHttp { client_id, .. }) => client_id.as_deref(),
            _ => None,
        };
        let record = authorize(url, client_id, |url| async move {
            tokio::task::spawn_blocking(move || webbrowser::open(&url))
                .await
                .map_err(|_| OAuthError::Browser)?
                .map_err(|_| OAuthError::Browser)
        })
        .await?;
        vault.write(record).await
    }

    /// Delete this server's local login. Does not revoke a remote grant.
    pub async fn logout(&self, server: &str) -> Result<()> {
        Vault::new(server, self.oauth_url(server)?)?.logout().await
    }
}

async fn discover(url: &str) -> Result<AuthorizationManager> {
    let mut manager = AuthorizationManager::new(url)
        .await
        .map_err(|_| OAuthError::Discovery)?;
    let metadata = manager
        .resolve_metadata()
        .await
        .map_err(|_| OAuthError::Discovery)?
        .metadata;
    manager.set_metadata(metadata);
    Ok(manager)
}

async fn authorize<F: Future<Output = Result<()>>>(
    url: &str,
    client_id: Option<&str>,
    open: impl FnOnce(String) -> F,
) -> Result<Record> {
    let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
        .await
        .map_err(|_| OAuthError::Callback)?;
    let redirect = format!(
        "http://{}/callback",
        listener.local_addr().map_err(|_| OAuthError::Callback)?
    );
    let mut manager = discover(url).await?;
    let store = InMemoryCredentialStore::new();
    manager.set_credential_store(store.clone());
    let scopes = manager.select_initial_scopes(&[]).await;
    let scopes: Vec<_> = scopes.iter().map(String::as_str).collect();
    let client_secret = if let Some(id) = client_id {
        manager
            .configure_client(OAuthClientConfig::new(id, &redirect))
            .map_err(|_| OAuthError::Registration)?;
        None
    } else {
        manager
            .register_client("Agentor", &redirect, &scopes)
            .await
            .map_err(|e| match e {
                AuthError::RegistrationFailed(reason) if reason.starts_with("HTTP 403 ") => {
                    OAuthError::Forbidden
                }
                _ => OAuthError::Registration,
            })?
            .client_secret
    };
    let login = manager
        .get_authorization_url(&scopes)
        .await
        .map_err(|_| OAuthError::Registration)?;
    let state = Url::parse(&login)
        .ok()
        .and_then(|u| {
            u.query_pairs()
                .find(|(k, _)| k == "state")
                .map(|(_, v)| v.into_owned())
        })
        .ok_or(OAuthError::Callback)?;
    let callback = callback(listener, state);
    let (response, ()) = tokio::try_join!(callback, open(login))?;
    manager
        .exchange_code_for_token_with_issuer(
            &response.code,
            &response.csrf_token,
            response.issuer.as_deref(),
        )
        .await
        .map_err(|_| OAuthError::Exchange)?;
    let credentials = store
        .load()
        .await
        .map_err(|_| OAuthError::Storage)?
        .ok_or(OAuthError::Exchange)?;
    Ok(Record {
        credentials,
        client_secret,
        redirect,
    })
}

async fn callback(listener: TcpListener, state: String) -> Result<AuthorizationCallback> {
    let (tx, mut rx) = mpsc::channel(1);
    let app = Router::new().route(
        "/callback",
        get(move |uri: Uri| {
            let tx = tx.clone();
            let expected = state.clone();
            async move {
                let query = uri.query().unwrap_or_default();
                let fields = url::form_urlencoded::parse(query.as_bytes());
                if !fields
                    .filter(|(k, _)| k == "state")
                    .map(|(_, v)| v)
                    .eq([expected])
                {
                    return (StatusCode::BAD_REQUEST, "Unexpected OAuth state.");
                }
                let result = if fields.into_iter().any(|(k, _)| k == "error") {
                    Err(OAuthError::Denied)
                } else {
                    AuthorizationCallback::from_redirect_url(&format!(
                        "http://127.0.0.1/callback?{query}"
                    ))
                    .map_err(|_| OAuthError::Callback)
                };
                let _ = tx.try_send(result);
                (
                    StatusCode::OK,
                    "Return to Agentor to check the sign-in result. You can close this tab.",
                )
            }
        }),
    );
    let (stop, stopped) = tokio::sync::oneshot::channel();
    let serve = axum::serve(listener, app).with_graceful_shutdown(async {
        let _ = stopped.await;
    });
    let receive = async {
        let result = rx.recv().await.ok_or(OAuthError::Callback)?;
        let _ = stop.send(());
        result
    };
    let (result, ()) = tokio::try_join!(receive, async {
        serve.await.map_err(|_| OAuthError::Callback)
    })?;
    Ok(result)
}

pub(crate) async fn restore(
    server: &str,
    url: &str,
    required: bool,
    client_id: Option<&str>,
) -> Result<Option<AuthorizationManager>> {
    if !url.starts_with("https://") {
        return Ok(None);
    }
    let vault = Vault::new(server, url)?;
    if !vault.exists()? {
        return if required {
            Err(OAuthError::Required)
        } else {
            Ok(None)
        };
    }
    let record = Arc::new(vault.read().await?);
    if client_id.is_some_and(|id| id != record.credentials.client_id) {
        return Err(OAuthError::Required);
    }
    let mut manager = discover(url).await?;
    manager.set_credential_store(RefreshStore(vault, record.clone()));
    if !manager
        .initialize_from_store()
        .await
        .map_err(|_| OAuthError::Required)?
    {
        return Err(OAuthError::Required);
    }
    let mut config = OAuthClientConfig::new(&record.credentials.client_id, &record.redirect);
    config.client_secret = record.client_secret.clone();
    manager
        .configure_client(config)
        .map_err(|_| OAuthError::Required)?;
    Ok(Some(manager))
}
