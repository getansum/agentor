//! MCP-specific records; keep the original service name and on-disk identity.
use crate::OAuthError;
use rmcp::transport::auth::{
    AuthError, CredentialRefreshGuard, CredentialStore, StoredCredentials,
};
use serde::{Deserialize, Serialize};
use std::sync::Arc;

#[derive(Serialize, Deserialize)]
pub(crate) struct Record {
    pub credentials: StoredCredentials,
    pub client_secret: Option<String>,
    pub redirect: String,
}

impl From<agentor_auth::StorageError> for OAuthError {
    fn from(value: agentor_auth::StorageError) -> Self {
        match value {
            agentor_auth::StorageError::Busy => Self::Busy,
            agentor_auth::StorageError::Storage => Self::Storage,
        }
    }
}

#[derive(Clone)]
pub(crate) struct Vault(agentor_auth::Vault);
impl Vault {
    pub fn new(server: &str, url: &str) -> Result<Self, OAuthError> {
        Ok(Self(agentor_auth::Vault::new(
            "agentor.mcp.v1",
            server,
            url,
        )?))
    }
    pub fn exists(&self) -> Result<bool, OAuthError> {
        Ok(self.0.exists()?)
    }
    pub async fn lock(&self) -> Result<std::fs::File, OAuthError> {
        Ok(self.0.lock().await?)
    }
    pub async fn read(&self) -> Result<Record, OAuthError> {
        Ok(self.0.read().await?)
    }
    pub async fn write(&self, record: Record) -> Result<(), OAuthError> {
        Ok(self.0.write(record).await?)
    }
    pub async fn logout(self) -> Result<(), OAuthError> {
        Ok(self.0.logout().await?)
    }
}

/// A live connection must never pick up a different login's refresh token.
#[derive(Clone)]
pub(crate) struct RefreshStore(pub Vault, pub Arc<Record>);

fn failed(_: OAuthError) -> AuthError {
    AuthError::CredentialStoreError("MCP credential unavailable".into())
}

#[async_trait::async_trait]
impl CredentialStore for RefreshStore {
    async fn load(&self) -> Result<Option<StoredCredentials>, AuthError> {
        let record = self.0.read().await.map_err(failed)?;
        if record.credentials.client_id != self.1.credentials.client_id
            || record.credentials.issuer != self.1.credentials.issuer
            || record.redirect != self.1.redirect
        {
            return Err(AuthError::AuthorizationRequired);
        }
        Ok(Some(record.credentials))
    }
    async fn save(&self, credentials: StoredCredentials) -> Result<(), AuthError> {
        self.0
            .write(Record {
                credentials,
                client_secret: self.1.client_secret.clone(),
                redirect: self.1.redirect.clone(),
            })
            .await
            .map_err(failed)
    }
    async fn clear(&self) -> Result<(), AuthError> {
        Err(AuthError::AuthorizationRequired)
    }
    async fn acquire_refresh_guard(&self) -> Result<Option<CredentialRefreshGuard>, AuthError> {
        Ok(Some(CredentialRefreshGuard::new(
            self.0.lock().await.map_err(failed)?,
        )))
    }
}
