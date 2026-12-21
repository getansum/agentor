//! Public failures shared by the account API and provider implementations.
use crate::StorageError;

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
    #[error("Invalid credential or authorization response")]
    Invalid,
    #[error(
        "z.ai sign-in failed during {0}; credentials were not saved. Retry or use a Coding Plan API key."
    )]
    ZaiStage(&'static str),
    #[error("Sign-in expired or revoked; run agentor auth login again")]
    Expired,
    #[error("Could not reach the authorization service")]
    Network,
    #[error("Yandex Cloud CLI is not available. Install yc and run agentor auth login yandex.")]
    YandexCli,
    #[error(
        "Yandex Cloud sign-in failed. Complete it in the browser or run agentor auth login yandex."
    )]
    YandexSignIn,
    #[error(
        "Yandex Cloud session expired or has no pinned profile. Run agentor auth login yandex."
    )]
    YandexExpired,
    #[error("Managed IAM tokens require https://apps.ai.api.cloud.yandex.net/v1.")]
    YandexEndpoint,
    #[error("Could not resolve a yc profile. Activate one in yc or pass --profile at sign-in.")]
    YandexProfile,
}
