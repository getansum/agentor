//! Provider-neutral account storage and credential lifecycle dispatch.
use crate::{AuthError, StorageError, Vault, chatgpt, yandex, zai_pat};
use serde::{Deserialize, Serialize};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

type Result<T> = std::result::Result<T, AuthError>;

// Keep the vault representation compatible with accounts written by earlier releases.
#[derive(Serialize, Deserialize, Clone)]
pub struct Credential {
    access: String,
    oauth: Option<chatgpt::Refresh>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    yandex: Option<yandex::Refresh>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    zai: Option<String>,
}

impl Credential {
    pub fn key(access: String) -> Self {
        Self {
            access,
            oauth: None,
            yandex: None,
            zai: None,
        }
    }

    pub(crate) fn chatgpt(access: String, refresh: chatgpt::Refresh) -> Self {
        Self {
            oauth: Some(refresh),
            ..Self::key(access)
        }
    }

    pub fn yandex_cli(access: String, profile: Option<String>, expires: u64) -> Self {
        Self {
            yandex: Some(yandex::Refresh::new(profile, expires)),
            ..Self::key(access)
        }
    }

    /// A z.ai business login token, kept separately from short-lived inference tokens.
    pub fn zai(business: String) -> Self {
        Self {
            zai: Some(business),
            ..Self::key(String::new())
        }
    }

    /// Validate z.ai subscription and obtain an ephemeral token without persisting it.
    pub async fn zai_token(&self) -> Result<String> {
        let business = self.zai.as_deref().ok_or(AuthError::Invalid)?;
        Ok(zai_pat::issue(business).await?.token)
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
    Zai,
    Key,
}

#[derive(Clone)]
pub struct Account {
    kind: Kind,
    vault: Vault,
    resource: String,
    zai_cache: std::sync::Arc<tokio::sync::Mutex<Option<zai_pat::Issued>>>,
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
        } else if id.starts_with("zai:") {
            Kind::Zai
        } else {
            Kind::Key
        };
        Ok(Self {
            kind,
            vault: Vault::new("agentor.models.v1", &format!("models:{id}"), resource)?,
            resource: resource.into(),
            zai_cache: Default::default(),
        })
    }

    pub fn new_id() -> String {
        uuid::Uuid::new_v4().to_string()
    }

    pub fn exists(&self) -> Result<bool> {
        Ok(self.vault.exists()?)
    }

    fn validate_resource(&self) -> Result<()> {
        match self.kind {
            Kind::ChatGpt => chatgpt::validate_resource(&self.resource),
            Kind::Yandex => yandex::validate_managed_url(&self.resource),
            Kind::Zai
                if self.resource.trim_end_matches('/') == "https://api.z.ai/api/coding/paas/v4" =>
            {
                Ok(())
            }
            Kind::Zai => Err(AuthError::Invalid),
            Kind::Key => Ok(()),
        }
    }

    fn validate_credential(&self, value: &Credential) -> Result<()> {
        if self.subscription() != value.subscription()
            || self.yandex() != value.yandex()
            || (self.kind == Kind::Zai) != value.zai.is_some()
        {
            return Err(AuthError::Invalid);
        }
        Ok(())
    }

    pub async fn save(&self, value: Credential) -> Result<()> {
        self.validate_resource()?;
        self.validate_credential(&value)?;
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
        self.validate_resource()?;
        let guard = self.locked().await?;
        if !self.exists()? {
            return Err(if self.yandex() {
                AuthError::YandexExpired
            } else {
                AuthError::Expired
            });
        }
        let mut record = self.vault.read::<Credential>().await?;
        self.validate_credential(&record)?;
        if let Some(business) = record.zai.as_deref() {
            let mut cache = self.zai_cache.lock().await;
            if let Some(issued) = cache.as_ref()
                && issued.expires_at > now().saturating_add(120)
                && rejected != Some(issued.token.as_str())
            {
                return Ok(issued.token.clone());
            }
            let issued = zai_pat::issue(business).await?;
            if rejected == Some(issued.token.as_str()) {
                *cache = None;
                return Err(AuthError::Expired);
            }
            let token = issued.token.clone();
            *cache = Some(issued);
            return Ok(token);
        }
        if let Some(refresh) = record.yandex.as_mut() {
            if let Some(next) = refresh.rotate_if_needed(&record.access, rejected).await? {
                record.access = next;
                self.vault.write(record.clone()).await?;
            }
            return Ok(record.access);
        }
        if let Some(refresh) = record.oauth.as_ref() {
            if !refresh.is_due(&record.access, rejected) {
                return Ok(record.access);
            }
            // Once rotation starts, finish saving even if the requesting turn is cancelled.
            let vault = self.vault.clone();
            return tokio::spawn(async move {
                let _guard = guard;
                let oauth = record.oauth.as_mut().ok_or(AuthError::Invalid)?;
                record.access = oauth.rotate().await?;
                vault.write(record.clone()).await?;
                Ok(record.access)
            })
            .await
            .map_err(|_| AuthError::Network)?;
        }
        if rejected.is_some() {
            return Err(AuthError::Expired);
        }
        Ok(record.access)
    }

    /// Always remove local access. False indicates remote revocation could not be confirmed.
    pub async fn logout(self) -> Result<bool> {
        let guard = self.locked().await?;
        let mut revoked = self.kind != Kind::Zai;
        if self.exists()?
            && let Some(oauth) = self.vault.read::<Credential>().await?.oauth
        {
            revoked = oauth.revoke().await?;
        }
        self.vault.remove_locked(guard).await?;
        Ok(revoked)
    }
}

pub(crate) fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vault_credential_layout_is_unchanged() -> std::result::Result<(), serde_json::Error> {
        for (fixture, subscription, yandex) in [
            (r#"{"access":"fixture","oauth":null}"#, false, false),
            (
                r#"{"access":"fixture","oauth":{"client":"c","refresh":"r","expires":150}}"#,
                true,
                false,
            ),
            (
                r#"{"access":"fixture","oauth":null,"yandex":{"profile":null,"expires":150}}"#,
                false,
                true,
            ),
            (
                r#"{"access":"fixture","oauth":null,"yandex":{"profile":"work","expires":150}}"#,
                false,
                true,
            ),
        ] {
            let credential: Credential = serde_json::from_str(fixture)?;
            assert_eq!(credential.access(), "fixture");
            assert_eq!(credential.subscription(), subscription);
            assert_eq!(credential.yandex(), yandex);
            assert_eq!(serde_json::to_string(&credential)?, fixture);
        }
        Ok(())
    }

    #[tokio::test]
    async fn zai_account_is_bound_to_official_endpoint() -> Result<()> {
        let account = Account::new("zai:test", "https://example.com/v1")?;
        assert!(matches!(
            account.save(Credential::zai("secret".into())).await,
            Err(AuthError::Invalid)
        ));
        assert!(matches!(account.token(None).await, Err(AuthError::Invalid)));
        Ok(())
    }

    #[tokio::test]
    async fn managed_account_rejects_another_resource_before_vault_access() -> Result<()> {
        let account = Account::new("yandex:test", "https://example.com/v1")?;
        let credential = Credential::yandex_cli("fixture".into(), Some("work".into()), 150);
        assert!(matches!(
            account.save(credential).await,
            Err(AuthError::YandexEndpoint)
        ));
        assert!(matches!(
            account.token(None).await,
            Err(AuthError::YandexEndpoint)
        ));
        Ok(())
    }
}
