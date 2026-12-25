use std::{borrow::Cow, env, sync::Arc};

use agentor_config::{
    ApiKeySource, Config, ModelConfig, Protocol, ProviderConfig, ProviderKind, WebSearchConfig,
};
use agentor_model::{
    LlamaCpp, ModelList, ModelProvider, Ollama, OpenAiCompatible, OpenAiConfigError, RetryPolicy,
    yandex::YandexAiStudio,
};
use thiserror::Error;
use toml_edit::Item;

use crate::auth::Method;

mod yandex;

pub(super) struct LoginSetup(Option<yandex::Prepared>);

impl LoginSetup {
    pub(super) fn apply(&self, provider: &mut Item) {
        if let Some(setup) = &self.0 {
            setup.apply(provider);
        }
    }

    pub(super) fn account_namespace(&self) -> Option<&'static str> {
        self.0.as_ref()?.credential.as_ref().map(|_| "yandex")
    }

    pub(super) fn into_credential(self) -> Option<agentor_auth::Credential> {
        self.0?.credential
    }
}

pub(super) async fn prepare_login(
    kind: ProviderKind,
    url: &str,
    method: &Method,
    folder: Option<&str>,
    existing: Option<&ProviderConfig>,
) -> Result<LoginSetup, Box<dyn std::error::Error>> {
    match kind {
        ProviderKind::YandexAiStudio => Ok(LoginSetup(Some(
            yandex::prepare(url, method, folder, existing).await?,
        ))),
        _ if matches!(method, Method::Yandex { .. }) || folder.is_some() => {
            Err("yc sign-in and --folder require the Yandex AI Studio provider".into())
        }
        _ => Ok(LoginSetup(None)),
    }
}

/// A provider initialization failure. Neither variant contains the API key.
#[derive(Debug, Error)]
pub enum ProviderSetupError {
    #[error("Provider is disconnected. Run agentor auth login.")]
    Disconnected,
    #[error(transparent)]
    Account(#[from] agentor_auth::AuthError),
    #[error("API key is not Unicode")]
    NonUnicodeApiKey,
    #[error("Unknown model connection")]
    UnknownConnection,
    #[error(transparent)]
    Provider(#[from] OpenAiConfigError),
}

/// Wire capability only; model-specific catalog metadata is checked separately.
pub(super) fn accepts_reasoning_effort(
    provider: &ProviderConfig,
    model: &ModelConfig,
    effort: agentor_protocol::ReasoningEffort,
) -> bool {
    let responses = provider.protocol == Protocol::Responses;
    match provider.kind {
        ProviderKind::OpenAi | ProviderKind::OpenAiCompatible => {
            OpenAiCompatible::accepts_reasoning_effort(
                &provider.base_url,
                responses,
                model.deepseek_thinking,
                effort,
            )
        }
        ProviderKind::YandexAiStudio => YandexAiStudio::accepts_reasoning_effort(responses, effort),
        ProviderKind::Ollama => Ollama::accepts_reasoning_effort(&model.id, effort),
        ProviderKind::LlamaCpp => LlamaCpp::accepts_reasoning_effort(effort),
    }
}

/// Builds a fresh inference adapter for a session without sending a request.
pub fn connect(
    config: &Config,
    model: &ModelConfig,
) -> Result<Arc<dyn ModelProvider>, ProviderSetupError> {
    let provider = config
        .providers()
        .get(&model.provider_name)
        .ok_or(ProviderSetupError::UnknownConnection)?;
    Ok(connection(provider, None)?.inference(model))
}

pub(super) enum Connection {
    OpenAi(OpenAiCompatible),
    Yandex(YandexAiStudio),
    Ollama(Ollama),
    LlamaCpp(LlamaCpp),
}

impl Connection {
    fn inference(self, model: &ModelConfig) -> Arc<dyn ModelProvider> {
        let vision = model.vision;
        match self {
            Self::OpenAi(client) => {
                let mut client = client.with_vision(vision);
                if model.deepseek_thinking {
                    client = client.deepseek_thinking();
                }
                if model.require_responses_state {
                    client = client.require_responses_state();
                }
                Arc::new(client)
            }
            Self::Yandex(client) => Arc::new(client.with_vision(vision)),
            Self::Ollama(client) => Arc::new(
                client
                    .with_vision(vision)
                    .with_context_window(model.context_window),
            ),
            Self::LlamaCpp(client) => Arc::new(client.with_vision(vision)),
        }
    }

    pub(super) async fn list_models(&self) -> Option<ModelList> {
        match self {
            Self::OpenAi(client) => client.list_models().await,
            Self::Yandex(client) => client.list_models().await,
            Self::Ollama(client) => client.list_models().await,
            Self::LlamaCpp(client) => client.list_models().await,
        }
    }
}

/// The adapter limits with the overrides of the connection applied.
fn retry_policy(transport: &agentor_config::TransportConfig) -> RetryPolicy {
    let default = RetryPolicy::default();
    let seconds = |value: Option<std::num::NonZeroU32>, default| {
        value.map_or(default, |n| std::time::Duration::from_secs(n.get().into()))
    };
    RetryPolicy {
        max_retries: transport
            .max_retries
            .map_or(default.max_retries, |n| n as usize),
        idle_timeout: seconds(transport.idle_timeout, default.idle_timeout),
        recovery_window: seconds(transport.recovery_window, default.recovery_window),
        max_delay: seconds(transport.max_retry_delay, default.max_delay),
        count_keep_alive: transport
            .count_keep_alive
            .unwrap_or(default.count_keep_alive),
    }
}

/// An override verifies a newly obtained credential before it is persisted.
pub(super) fn connection(
    p: &ProviderConfig,
    pending_token: Option<&str>,
) -> Result<Connection, ProviderSetupError> {
    let url = p.base_url.as_str();
    let (token, account) = match (pending_token, &p.api_key) {
        (Some(token), _) => (Some(Cow::Borrowed(token)), None),
        (None, ApiKeySource::Stored { id, .. }) => {
            let account = agentor_auth::Account::new(id, url)?;
            if !account.exists()? {
                return Err(ProviderSetupError::Disconnected);
            }
            (None, Some(account))
        }
        (None, source) => (key(source)?, None),
    };
    let responses = p.protocol == Protocol::Responses;
    let policy = retry_policy(&p.transport);
    Ok(match p.kind {
        ProviderKind::YandexAiStudio => {
            let folder = &p
                .yandex
                .as_ref()
                .ok_or(ProviderSetupError::UnknownConnection)?
                .folder_id;
            let mut client =
                YandexAiStudio::new(url, token.as_deref(), folder)?.with_retry_policy(policy);
            if let Some(account) = account {
                client = client.with_account(account)?;
            }
            Connection::Yandex(if responses {
                client.responses()
            } else {
                client
            })
        }
        ProviderKind::Ollama => {
            let mut client = Ollama::new(url, token.as_deref())?.with_retry_policy(policy);
            if let Some(account) = account {
                client = client.with_account(account)?;
            }
            Connection::Ollama(client)
        }
        ProviderKind::LlamaCpp => {
            let mut client = LlamaCpp::new(url, token.as_deref())?.with_retry_policy(policy);
            if let Some(account) = account {
                client = client.with_account(account)?;
            }
            if p.transport.replay_reasoning != Some(false) {
                client = client.echo_reasoning();
            }
            Connection::LlamaCpp(client)
        }
        ProviderKind::OpenAi | ProviderKind::OpenAiCompatible => {
            let field = p.transport.output_limit_field.map(|field| match field {
                agentor_config::OutputLimitField::MaxTokens => {
                    agentor_model::OutputLimitField::MaxTokens
                }
                agentor_config::OutputLimitField::MaxCompletionTokens => {
                    agentor_model::OutputLimitField::MaxCompletionTokens
                }
            });
            let mut client = OpenAiCompatible::new(url, token.as_deref())?
                .with_retry_policy(policy)
                .with_output_limit_field(field)
                .with_stream_usage(p.transport.stream_usage.unwrap_or(true));
            if let Some(account) = account {
                client = client.with_account(account)?;
            }
            // Official DeepSeek and Z.ai GLM chat endpoints expect their
            // reasoning back; the replay is lenient, so portable history
            // alone still works after restore or compaction.
            if !responses && (OpenAiCompatible::is_zai(url) || OpenAiCompatible::is_deepseek(url)) {
                client = client.reasoning_replay();
            } else if !responses
                && p.kind == ProviderKind::OpenAiCompatible
                && p.transport.replay_reasoning != Some(false)
            {
                client = client.echo_reasoning();
            }
            Connection::OpenAi(match (responses, p.transport.reasoning_summaries) {
                (false, _) => client,
                (true, Some(true)) => client.responses().reasoning_summaries(),
                (true, _) => client.responses(),
            })
        }
    })
}

/// Provider-specific routing dimensions beyond the credential and endpoint.
pub(super) fn catalog_scope(p: &ProviderConfig) -> (&'static str, Option<&str>) {
    match p.kind {
        ProviderKind::YandexAiStudio => (
            "yandex-ai-studio",
            p.yandex.as_ref().map(|y| y.folder_id.as_ref()),
        ),
        ProviderKind::OpenAi | ProviderKind::OpenAiCompatible => ("openai", None),
        ProviderKind::Ollama => ("ollama", None),
        ProviderKind::LlamaCpp => ("llama-cpp", None),
    }
}

/// Local endpoints are authoritative for their model identities and capabilities.
pub(super) fn uses_reference_catalog(p: &ProviderConfig) -> bool {
    match p.kind {
        ProviderKind::OpenAi | ProviderKind::OpenAiCompatible | ProviderKind::YandexAiStudio => {
            true
        }
        ProviderKind::Ollama | ProviderKind::LlamaCpp => false,
    }
}

pub(super) fn key(source: &ApiKeySource) -> Result<Option<Cow<'_, str>>, ProviderSetupError> {
    Ok(match source {
        ApiKeySource::Anonymous => None,
        ApiKeySource::Disconnected | ApiKeySource::Stored { .. } => {
            return Err(ProviderSetupError::Disconnected);
        }
        ApiKeySource::Env(name) => optional_api_key(env::var(name))?.map(Cow::Owned),
        ApiKeySource::Inline(key) => Some(Cow::Borrowed(key.as_ref())),
    })
}

/// The search settings with the key read from its source.
pub(super) fn web_search(config: &Config) -> Result<crate::tools::WebSearch, ProviderSetupError> {
    Ok(match config.web_search() {
        WebSearchConfig::Exa { api_key } => crate::tools::WebSearch::Exa {
            api_key: match api_key {
                Some(source) => key(source)?.map(Arc::from),
                None => None,
            },
        },
        WebSearchConfig::DuckDuckGo => crate::tools::WebSearch::DuckDuckGo,
    })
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
        let config = Config::validate_text(
            std::path::Path::new("fixture.toml"),
            r#"
            [providers.fixture]
            type = 'openai-compatible'
            base_url = 'http://localhost/v1'
            api_key = 'fixture-key'
        "#,
        )
        .unwrap();
        let mut provider = config.providers()["fixture"].clone();
        assert!(connection(&provider, None).is_ok());

        provider.base_url = "file:///unused".parse().unwrap();
        assert!(matches!(
            connection(&provider, None),
            Err(ProviderSetupError::Provider(
                OpenAiConfigError::InvalidBaseUrl
            ))
        ));
    }

    /// Chat endpoints get their reasoning back unless the connection opts out.
    #[test]
    fn chat_connections_replay_reasoning_unless_they_opt_out() {
        let provider_of = |kind: &str, url: &str, protocol: Option<&str>| {
            let text = format!(
                r#"
                [providers.fixture]
                type = '{kind}'
                base_url = '{url}'
                api_key = 'fixture-key'
                {}
                "#,
                protocol
                    .map(|protocol| format!("protocol = '{protocol}'"))
                    .unwrap_or_default()
            );
            Config::validate_text(std::path::Path::new("fixture.toml"), &text)
                .unwrap()
                .providers()["fixture"]
                .clone()
        };
        let provider_for =
            |url: &str, protocol: Option<&str>| provider_of("openai-compatible", url, protocol);
        let replays = |provider: &ProviderConfig| match connection(provider, None).unwrap() {
            Connection::OpenAi(client) => client.replays_reasoning(),
            Connection::LlamaCpp(client) => client.replays_reasoning(),
            _ => panic!("expected a Chat Completions connection"),
        };
        assert!(replays(&provider_for("https://api.deepseek.com/v1", None)));
        assert!(replays(&provider_for(
            "https://api.z.ai/api/coding/paas/v4",
            None
        )));
        for mut local in [
            provider_for("http://localhost:8000/v1", None),
            provider_of("llama-cpp", "http://localhost:8080", None),
        ] {
            assert!(replays(&local));
            local.transport.replay_reasoning = Some(false);
            assert!(!replays(&local));
        }
        // Responses carries its own continuation state instead.
        assert!(!replays(&provider_for(
            "https://api.deepseek.com/v1",
            Some("responses")
        )));
    }
}
