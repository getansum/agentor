//! Yandex Cloud CLI credentials. Yandex ID OAuth tokens are no longer accepted
//! for Cloud API access, so the CLI session is the supported user credential.
use crate::{AuthError, account::now};
use serde::{Deserialize, Serialize};
use std::{future::Future, time::Duration};
use tokio::process::Command;

pub const TOKEN_TTL_SECONDS: u64 = 11 * 60 * 60;
const QUIET_TIMEOUT: Duration = Duration::from_secs(10);
const INTERACTIVE_TIMEOUT: Duration = Duration::from_secs(300);
const FOLDER_TIMEOUT: Duration = Duration::from_secs(5);
const MANAGED_URL: &str = "https://apps.ai.api.cloud.yandex.net/v1";

type Result<T> = std::result::Result<T, AuthError>;

/// Restrict managed IAM tokens to the official AI Studio HTTPS base.
pub fn validate_managed_url(base: &str) -> Result<()> {
    if base == MANAGED_URL || base.strip_suffix('/') == Some(MANAGED_URL) {
        Ok(())
    } else {
        Err(AuthError::YandexEndpoint)
    }
}

#[derive(Serialize, Deserialize, Clone)]
pub(crate) struct Refresh {
    profile: Option<String>,
    expires: u64,
}

impl Refresh {
    pub(crate) fn new(profile: Option<String>, expires: u64) -> Self {
        Self { profile, expires }
    }

    fn profile_to_refresh(
        &self,
        access: &str,
        rejected: Option<&str>,
        now: u64,
    ) -> Result<Option<&str>> {
        // Legacy accounts can keep using a valid cached token but cannot mint
        // another without first pinning a profile at login.
        let early_refresh = if self.profile.is_some() { 90 } else { 0 };
        if self.expires > now.saturating_add(early_refresh) && rejected != Some(access) {
            return Ok(None);
        }
        self.profile
            .as_deref()
            .filter(|profile| valid_profile(profile))
            .map(Some)
            .ok_or(AuthError::YandexExpired)
    }

    pub(crate) async fn rotate_if_needed(
        &mut self,
        access: &str,
        rejected: Option<&str>,
    ) -> Result<Option<String>> {
        let Some(profile) = self.profile_to_refresh(access, rejected, now())? else {
            return Ok(None);
        };
        let next = token(Some(profile), false).await?;
        self.accept_token(access, rejected, next, now())
    }

    fn accept_token(
        &mut self,
        access: &str,
        rejected: Option<&str>,
        next: String,
        now: u64,
    ) -> Result<Option<String>> {
        // The CLI may return a cached token. Its original expiry must not be
        // extended, and a token rejected by the server must not be retried.
        if next == access {
            return if rejected == Some(access) || self.expires <= now {
                Err(AuthError::YandexExpired)
            } else {
                Ok(None)
            };
        }
        self.expires = now.saturating_add(TOKEN_TTL_SECONDS);
        Ok(Some(next))
    }
}

/// Prints no token material: `yc` diagnostics are never included in errors.
fn remove_credential_env(command: &mut Command) {
    for name in [
        "YC_API_KEY",
        "YC_TOKEN",
        "YC_IAM_TOKEN",
        "YC_SERVICE_ACCOUNT_KEY_FILE",
        "YC_SERVICE_ACCOUNT_KEY",
    ] {
        command.env_remove(name);
    }
}

async fn run(
    args: &[&str],
    profile: Option<&str>,
    timeout: Duration,
    interactive: bool,
) -> Result<String> {
    let mut command = Command::new("yc");
    command
        .args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    if let Some(profile) = profile {
        if !valid_profile(profile) {
            return Err(AuthError::YandexProfile);
        }
        command.arg(format!("--profile={profile}"));
    }
    remove_credential_env(&mut command);
    let child = command.spawn().map_err(|_| AuthError::YandexCli)?;
    let output = match tokio::time::timeout(timeout, child.wait_with_output()).await {
        Ok(Ok(output)) => output,
        Ok(Err(_)) => return Err(AuthError::YandexCli),
        Err(_) if interactive => return Err(AuthError::YandexSignIn),
        Err(_) => return Err(AuthError::YandexExpired),
    };
    if !output.status.success() {
        return Err(if interactive {
            AuthError::YandexSignIn
        } else {
            AuthError::YandexExpired
        });
    }
    String::from_utf8(output.stdout).map_err(|_| AuthError::YandexCli)
}

fn single_value(value: String) -> Result<String> {
    let value = value.trim();
    if value.is_empty() || !value.bytes().all(|byte| byte.is_ascii_graphic()) {
        return Err(AuthError::YandexCli);
    }
    Ok(value.to_owned())
}

fn valid_profile(profile: &str) -> bool {
    !profile.is_empty() && profile == profile.trim() && !profile.chars().any(char::is_control)
}

async fn resolve_with<F: Future<Output = Result<String>>>(
    profile: Option<&str>,
    list: impl FnOnce() -> F,
) -> Result<String> {
    if let Some(profile) = profile {
        return valid_profile(profile)
            .then(|| profile.to_owned())
            .ok_or(AuthError::YandexProfile);
    }
    let output = list().await.map_err(|error| match error {
        AuthError::YandexExpired => AuthError::YandexProfile,
        other => other,
    })?;
    // `yc config profile list` prints each profile on its own line and
    // appends " ACTIVE" to the selected profile. Refuse ambiguous output.
    let mut active = output
        .lines()
        .filter_map(|line| line.strip_suffix(" ACTIVE"));
    let profile = active.next().ok_or(AuthError::YandexProfile)?;
    if !valid_profile(profile) || active.next().is_some() {
        return Err(AuthError::YandexProfile);
    }
    Ok(profile.to_owned())
}

/// Pin an explicitly selected profile or resolve the current one before login.
pub async fn resolve_profile(profile: Option<&str>) -> Result<String> {
    resolve_with(profile, || {
        run(&["config", "profile", "list"], None, FOLDER_TIMEOUT, false)
    })
    .await
}

/// Mints a user IAM token. Interactive login may open the browser; background
/// refreshes are bounded and fail fast instead of surprising a running turn.
pub async fn token(profile: Option<&str>, interactive: bool) -> Result<String> {
    run(
        &["iam", "create-token"],
        profile,
        if interactive {
            INTERACTIVE_TIMEOUT
        } else {
            QUIET_TIMEOUT
        },
        interactive,
    )
    .await
    .and_then(single_value)
}

/// Reads the folder configured in the active or selected `yc` profile.
pub async fn folder(profile: Option<&str>) -> Result<Option<String>> {
    let result = run(
        &["config", "get", "folder-id"],
        profile,
        FOLDER_TIMEOUT,
        false,
    )
    .await
    .and_then(single_value);
    Ok(match result {
        Ok(value) => Some(value),
        // A profile without a folder is normal and may be resolved from AI Studio.
        Err(AuthError::YandexExpired) => None,
        Err(error) => return Err(error),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn managed_endpoint_requires_the_official_https_base() -> Result<()> {
        validate_managed_url(MANAGED_URL)?;
        validate_managed_url(&format!("{MANAGED_URL}/"))?;
        for invalid in [
            "http://apps.ai.api.cloud.yandex.net/v1",
            "https://apps.ai.api.cloud.yandex.net:8443/v1",
            "https://apps.ai.api.cloud.yandex.net.evil.example/v1",
            "https://apps.ai.api.cloud.yandex.net@evil.example/v1",
            "https://apps.ai.api.cloud.yandex.net/v1/models",
            "https://apps.ai.api.cloud.yandex.net/v1?query",
            "https://apps.ai.api.cloud.yandex.net/v1#fragment",
        ] {
            assert!(matches!(
                validate_managed_url(invalid),
                Err(AuthError::YandexEndpoint)
            ));
        }
        Ok(())
    }

    #[tokio::test]
    async fn explicit_profile_does_not_consult_the_active_profile() -> Result<()> {
        let profile = resolve_with(Some("work project"), || async {
            panic!("explicit profile must not query the active profile")
        })
        .await?;
        assert_eq!(profile, "work project");
        Ok(())
    }

    #[tokio::test]
    async fn missing_profile_uses_unique_active_profile() -> Result<()> {
        let profile = resolve_with(None, || async {
            Ok("default\nwork project ACTIVE\n".into())
        })
        .await?;
        assert_eq!(profile, "work project");
        for invalid in [
            "",
            "default\nwork\n",
            "default ACTIVE\nwork ACTIVE\n",
            " ACTIVE\n",
        ] {
            assert!(matches!(
                resolve_with(None, || async { Ok(invalid.into()) }).await,
                Err(AuthError::YandexProfile)
            ));
        }
        Ok(())
    }

    #[tokio::test]
    async fn legacy_record_never_mints_a_token() -> Result<()> {
        let mut expired = Refresh::new(None, 0);
        assert!(matches!(
            expired.rotate_if_needed("cached", None).await,
            Err(AuthError::YandexExpired)
        ));
        let mut fresh = Refresh::new(None, u64::MAX);
        assert!(matches!(
            fresh.rotate_if_needed("cached", Some("cached")).await,
            Err(AuthError::YandexExpired)
        ));
        assert_eq!(fresh.rotate_if_needed("cached", Some("stale")).await?, None);
        assert_eq!(fresh.rotate_if_needed("cached", None).await?, None);
        // Unlike pinned accounts, legacy tokens remain usable until actual expiry.
        assert_eq!(
            Refresh::new(None, 101).profile_to_refresh("cached", None, 100)?,
            None
        );
        Ok(())
    }

    #[test]
    fn cached_cli_token_does_not_extend_expiry_or_retry_rejected_token() -> Result<()> {
        let mut refresh = Refresh::new(Some("work".into()), 200);
        assert_eq!(
            refresh.accept_token("cached", None, "cached".into(), 150)?,
            None
        );
        assert_eq!(refresh.expires, 200);
        assert!(matches!(
            refresh.accept_token("cached", Some("cached"), "cached".into(), 150),
            Err(AuthError::YandexExpired)
        ));
        assert!(matches!(
            refresh.accept_token("cached", None, "cached".into(), 200),
            Err(AuthError::YandexExpired)
        ));
        assert_eq!(refresh.expires, 200);
        assert_eq!(
            refresh.accept_token("cached", Some("cached"), "new".into(), 150)?,
            Some("new".into())
        );
        assert_eq!(refresh.expires, 150 + TOKEN_TTL_SECONDS);
        Ok(())
    }

    #[test]
    fn rotation_selects_only_the_pinned_profile() -> Result<()> {
        let refresh = Refresh::new(Some("work".into()), 200);
        assert_eq!(refresh.profile_to_refresh("cached", None, 100)?, None);
        assert_eq!(
            refresh.profile_to_refresh("cached", Some("cached"), 100)?,
            Some("work")
        );
        assert_eq!(
            refresh.profile_to_refresh("cached", None, 110)?,
            Some("work")
        );
        Ok(())
    }
}
