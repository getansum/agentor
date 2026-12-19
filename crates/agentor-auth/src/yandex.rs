//! Yandex Cloud CLI credentials. Yandex ID OAuth tokens are no longer accepted
//! for Cloud API access, so the CLI session is the supported user credential.
use crate::AuthError;
use std::time::Duration;
use tokio::process::Command;

pub const TOKEN_TTL_SECONDS: u64 = 11 * 60 * 60;
const QUIET_TIMEOUT: Duration = Duration::from_secs(10);
const INTERACTIVE_TIMEOUT: Duration = Duration::from_secs(300);
const FOLDER_TIMEOUT: Duration = Duration::from_secs(5);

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
) -> Result<String, AuthError> {
    let mut command = Command::new("yc");
    command
        .args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    if let Some(profile) = profile {
        command.args(["--profile", profile]);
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
    let value = String::from_utf8(output.stdout).map_err(|_| AuthError::YandexCli)?;
    let value = value.trim();
    if value.is_empty() || !value.bytes().all(|byte| byte.is_ascii_graphic()) {
        return Err(AuthError::YandexCli);
    }
    Ok(value.to_owned())
}

/// Mints a user IAM token. Interactive login may open the browser; background
/// refreshes are bounded and fail fast instead of surprising a running turn.
pub async fn token(profile: Option<&str>, interactive: bool) -> Result<String, AuthError> {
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
}

/// Reads the folder configured in the active or selected `yc` profile.
pub async fn folder(profile: Option<&str>) -> Result<Option<String>, AuthError> {
    let result = run(
        &["config", "get", "folder-id"],
        profile,
        FOLDER_TIMEOUT,
        false,
    )
    .await;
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
    fn token_ttl_refreshes_before_the_twelve_hour_limit() {
        assert_eq!(TOKEN_TTL_SECONDS, 11 * 60 * 60);
    }
}
