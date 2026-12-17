use std::{borrow::Cow, env};

use agentor_config::{ApiKeySource, ModelConfig};
use agentor_model::{OpenAiCompatible, OpenAiConfigError};
use thiserror::Error;

/// A provider initialization failure. Neither variant contains the API key.
#[derive(Debug, Error)]
pub enum ProviderSetupError {
    #[error("API key is not Unicode")]
    NonUnicodeApiKey,
    #[error(transparent)]
    Provider(#[from] OpenAiConfigError),
}

/// Builds the provider for the selected model without sending a request.
/// Uses the inline key or reads the configured environment variable. An unset
/// or empty API key variable means the provider uses no authentication.
pub fn connect(model: &ModelConfig) -> Result<OpenAiCompatible, ProviderSetupError> {
    let api_key = match &model.api_key {
        ApiKeySource::Env(name) => optional_api_key(env::var(name))?.map(Cow::Owned),
        ApiKeySource::Inline(key) => Some(Cow::Borrowed(key.as_ref())),
    };
    Ok(OpenAiCompatible::new(
        model.base_url.as_str(),
        api_key.as_deref(),
    )?)
}

fn optional_api_key(
    value: Result<String, env::VarError>,
) -> Result<Option<String>, ProviderSetupError> {
    match value {
        Ok(key) if !key.is_empty() => Ok(Some(key)),
        Ok(_) | Err(env::VarError::NotPresent) => Ok(None),
        Err(env::VarError::NotUnicode(_)) => Err(ProviderSetupError::NonUnicodeApiKey),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_and_empty_keys_are_optional() {
        assert_eq!(
            optional_api_key(Err(env::VarError::NotPresent)).unwrap(),
            None
        );
        assert_eq!(optional_api_key(Ok(String::new())).unwrap(), None);
    }

    #[test]
    fn nonempty_key_is_passed_through_without_trimming() {
        let key = " fixture-key ";
        assert_eq!(
            optional_api_key(Ok(key.to_owned())).unwrap().as_deref(),
            Some(key)
        );
    }

    #[test]
    fn non_unicode_key_keeps_the_old_diagnostic_without_the_value() {
        let error =
            optional_api_key(Err(env::VarError::NotUnicode("fixture-value".into()))).unwrap_err();
        assert!(matches!(error, ProviderSetupError::NonUnicodeApiKey));
        assert_eq!(error.to_string(), "API key is not Unicode");
        assert_eq!(format!("{error:?}"), "NonUnicodeApiKey");
    }

    #[test]
    fn connect_uses_the_configured_url_and_preserves_constructor_errors() {
        let mut model = ModelConfig {
            provider_name: "fixture".into(),
            alias: "fixture".into(),
            id: "fixture".into(),
            context_window: None,
            max_output_tokens: None,
            base_url: "http://localhost/v1".parse().unwrap(),
            api_key: ApiKeySource::Inline("fixture-key".into()),
        };
        assert!(connect(&model).is_ok());

        model.base_url = "file:///unused".parse().unwrap();
        assert!(matches!(
            connect(&model),
            Err(ProviderSetupError::Provider(
                OpenAiConfigError::InvalidBaseUrl
            ))
        ));
    }
}
