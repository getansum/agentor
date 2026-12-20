use std::sync::Arc;

use crate::{ConfigError, Protocol, input::valid_name};

pub(crate) const DEFAULT_BASE_URL: &str = "https://apps.ai.api.cloud.yandex.net/v1";
pub(crate) const DEFAULT_PROTOCOL: Protocol = Protocol::ChatCompletions;

/// Yandex AI Studio settings for a provider connection.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct YandexConfig {
    pub folder_id: Arc<str>,
    /// Legacy TOML field; managed IAM credentials keep the profile on the account.
    pub yc_profile: Option<Arc<str>>,
}

pub(crate) fn validate(
    is_yandex: bool,
    folder_id: Option<String>,
    yc_profile: Option<String>,
    error: impl Fn(&'static str, &'static str) -> ConfigError,
) -> Result<Option<YandexConfig>, ConfigError> {
    if !is_yandex {
        if folder_id.is_some() {
            return Err(error(
                "",
                "folder_id is only valid for a Yandex AI Studio provider",
            ));
        }
        if yc_profile.is_some() {
            return Err(error(
                ".yc_profile",
                "yc_profile is only valid for a Yandex AI Studio provider",
            ));
        }
        return Ok(None);
    }
    let folder_id = folder_id.ok_or_else(|| {
        error(
            ".folder_id",
            "expected the Yandex Cloud folder id for a Yandex AI Studio provider",
        )
    })?;
    if !valid_name(&folder_id) {
        return Err(error(".folder_id", "invalid Yandex Cloud folder id"));
    }
    if yc_profile.as_deref().is_some_and(|p| !valid_name(p)) {
        return Err(error(".yc_profile", "invalid Yandex Cloud CLI profile"));
    }
    Ok(Some(YandexConfig {
        folder_id: folder_id.into(),
        yc_profile: yc_profile.map(Into::into),
    }))
}
