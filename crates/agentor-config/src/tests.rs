use std::{fs, io, num::NonZeroU32, path::PathBuf};

use crate::{
    ApiKeySource, Config, ConfigError, EditConflictStrategy, EditFormat, PromptFileError,
    PromptOverride, prompt::MAX_PROMPT_BYTES,
};

const CONFIG: &str = r#"
[defaults]
model = "opencodex/primary"

[providers.opencodex]
type = "openai-compatible"
base_url = "http://localhost:8000/v1"
api_key_env = "AGENTOR_TEST_UNSET_KEY"

[providers.opencodex.models.fast]
id = "example-fast"

[providers.opencodex.models.primary]
id = "vendor/example-primary"
"#;

fn write_config(contents: &str) -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("agentor.toml");
    fs::write(&path, contents).unwrap();
    (dir, path)
}

#[test]
fn local_providers_default_to_anonymous_server_roots_and_keep_model_aliases() {
    use crate::{Protocol, ProviderKind};
    for (kind, expected_kind, protocol, root) in [
        (
            "ollama",
            ProviderKind::Ollama,
            Protocol::OllamaNative,
            "http://127.0.0.1:11434/",
        ),
        (
            "llama-cpp",
            ProviderKind::LlamaCpp,
            Protocol::ChatCompletions,
            "http://127.0.0.1:8080/",
        ),
    ] {
        let contents = format!(
            r#"
[defaults]
model = "local/fast"
[providers.local]
type = "{kind}"
[providers.local.models.fast]
id = "vendor/model:tag"
"#
        );
        let config =
            Config::validate_text(std::path::Path::new("agentor.toml"), &contents).unwrap();
        let provider = config.provider("local").unwrap();
        assert_eq!(provider.kind, expected_kind);
        assert_eq!(provider.protocol, protocol);
        assert_eq!(provider.base_url.as_str(), root);
        assert!(provider.discovery);
        assert!(provider.yandex.is_none());
        assert!(matches!(provider.api_key, ApiKeySource::Anonymous));
        assert_eq!(config.default_model().unwrap().id, "vendor/model:tag");
    }
}

#[test]
fn local_providers_accept_custom_roots_and_static_credential_sources() {
    for (kind, protocol) in [
        ("ollama", "ollama-native"),
        ("llama-cpp", "chat-completions"),
    ] {
        for (fields, expected) in [
            ("auth = 'none'", "anonymous"),
            ("api_key_env = 'LOCAL_KEY'", "env"),
            ("api_key = 'test-key'", "inline"),
            (
                "auth = 'stored'\naccount = 'default'\naccounts.default = 'key:some-id'",
                "stored",
            ),
            ("auth = 'stored'", "disconnected"),
        ] {
            let contents = format!(
                r#"
[providers.local]
type = "{kind}"
base_url = "https://proxy.example.test/prefix"
protocol = "{protocol}"
{fields}
"#
            );
            let config =
                Config::validate_text(std::path::Path::new("agentor.toml"), &contents).unwrap();
            let provider = config.provider("local").unwrap();
            assert_eq!(
                provider.base_url.as_str(),
                "https://proxy.example.test/prefix"
            );
            let actual = match &provider.api_key {
                ApiKeySource::Anonymous => "anonymous",
                ApiKeySource::Env(var) if var == "LOCAL_KEY" => "env",
                ApiKeySource::Inline(key) if key.as_ref() == "test-key" => "inline",
                ApiKeySource::Stored { account, id }
                    if account == "default" && id == "key:some-id" =>
                {
                    "stored"
                }
                ApiKeySource::Disconnected => "disconnected",
                _ => panic!("Unexpected authentication source"),
            };
            assert_eq!(actual, expected);
            assert_eq!(provider.discovery, expected != "disconnected");
        }
    }
}

#[test]
fn local_protocols_cannot_be_overridden_or_used_by_other_providers() {
    for (kind, protocol) in [
        ("ollama", "responses"),
        ("ollama", "chat-completions"),
        ("llama-cpp", "responses"),
        ("llama-cpp", "ollama-native"),
        ("openai-compatible", "ollama-native"),
        ("openai", "ollama-native"),
        ("yandex-ai-studio", "ollama-native"),
    ] {
        let contents = format!("[providers.local]\ntype = '{kind}'\nprotocol = '{protocol}'\n");
        assert!(matches!(
            Config::validate_text(std::path::Path::new("agentor.toml"), &contents),
            Err(ConfigError::InvalidField { field, .. }) if field == "providers.local.protocol"
        ));
    }
}

#[test]
fn continuation_modes_are_explicit_and_match_the_wire_protocol() {
    let config = |kind, protocol, option| {
        let text = format!(
            r#"
[defaults]
model = "fixture/primary"
[providers.fixture]
type = "{kind}"
protocol = "{protocol}"
base_url = "https://fixture.invalid/v1"
auth = "none"
[providers.fixture.models.primary]
id = "fixture-model"
{option} = true
"#
        );
        Config::validate_text(std::path::Path::new("fixture.toml"), &text)
    };
    let deepseek = config("openai-compatible", "chat-completions", "deepseek_thinking").unwrap();
    assert!(deepseek.default_model().unwrap().deepseek_thinking);
    let responses = config("openai-compatible", "responses", "require_responses_state").unwrap();
    assert!(responses.default_model().unwrap().require_responses_state);
    for (protocol, option) in [
        ("responses", "deepseek_thinking"),
        ("chat-completions", "require_responses_state"),
    ] {
        assert!(
            matches!(config("openai-compatible", protocol, option), Err(ConfigError::InvalidField { field, .. }) if field.ends_with(option))
        );
    }
}

#[test]
fn transport_and_sampling_overrides_are_validated_against_the_protocol() {
    let config = |protocol: &str, provider: &str, model: &str| {
        let text = format!(
            r#"
[defaults]
model = "fixture/primary"
[providers.fixture]
type = "openai-compatible"
protocol = "{protocol}"
base_url = "https://fixture.invalid/v1"
auth = "none"
{provider}
[providers.fixture.models.primary]
id = "fixture-model"
{model}
"#
        );
        Config::validate_text(std::path::Path::new("fixture.toml"), &text)
    };
    let chat = config(
        "chat-completions",
        "max_retries = 0\nidle_timeout = 900\ncount_keep_alive = true\noutput_limit_field = \"max_tokens\"\nstream_usage = false\nreplay_reasoning = true",
        "temperature = 0.2\ntop_p = 0.9",
    )
    .unwrap();
    let transport = chat.providers()["fixture"].transport;
    assert_eq!(transport.max_retries, Some(0));
    assert_eq!(transport.idle_timeout.unwrap().get(), 900);
    assert_eq!(
        transport.output_limit_field,
        Some(crate::OutputLimitField::MaxTokens)
    );
    assert_eq!(transport.stream_usage, Some(false));
    assert_eq!(transport.replay_reasoning, Some(true));
    assert_eq!(transport.count_keep_alive, Some(true));
    assert_eq!(transport.recovery_window, None);
    let model = chat.default_model().unwrap();
    assert_eq!((model.temperature, model.top_p), (Some(0.2), Some(0.9)));

    let responses = config("responses", "reasoning_summaries = true", "").unwrap();
    assert_eq!(
        responses.providers()["fixture"]
            .transport
            .reasoning_summaries,
        Some(true)
    );
    for (protocol, provider, model, field) in [
        ("responses", "stream_usage = false", "", "stream_usage"),
        (
            "responses",
            "replay_reasoning = true",
            "",
            "replay_reasoning",
        ),
        (
            "responses",
            "output_limit_field = \"max_tokens\"",
            "",
            "output_limit_field",
        ),
        (
            "chat-completions",
            "reasoning_summaries = true",
            "",
            "reasoning_summaries",
        ),
        ("chat-completions", "", "temperature = 2.5", "temperature"),
        ("chat-completions", "", "top_p = 0.0", "top_p"),
    ] {
        assert!(
            matches!(config(protocol, provider, model), Err(ConfigError::InvalidField { field: actual, .. }) if actual.ends_with(field)),
            "{field}"
        );
    }
}

#[test]
fn yandex_provider_uses_subscription_defaults_and_full_model_id() {
    let contents = r#"
[defaults]
model = "yandex/fast"

[providers.yandex]
type = "yandex-ai-studio"
folder_id = "b1gfixture"
api_key_env = "YC_IAM_TOKEN"

[providers.yandex.models.fast]
id = "gpt://b1gfixture/deepseek-v4.1-flash/latest"
context_window = 1048576
max_output_tokens = 32768
vision = true
"#;
    let (_dir, path) = write_config(contents);
    let config = Config::load(path).unwrap();
    let model = config.default_model().unwrap();
    assert_eq!(model.provider_name, "yandex");
    assert_eq!(model.alias, "fast");
    assert_eq!(model.id, "gpt://b1gfixture/deepseek-v4.1-flash/latest");
    assert_eq!(
        config
            .provider(&model.provider_name)
            .unwrap()
            .base_url
            .as_str(),
        "https://apps.ai.api.cloud.yandex.net/v1"
    );
    assert_eq!(
        config
            .provider(&model.provider_name)
            .unwrap()
            .yandex
            .as_ref()
            .unwrap()
            .folder_id
            .as_ref(),
        "b1gfixture"
    );
    assert_eq!(model.vision, Some(true));
}

#[test]
fn yandex_provider_requires_a_folder() {
    let contents = r#"
[defaults]
model = "yandex/fast"

[providers.yandex]
type = "yandex-ai-studio"
api_key_env = "YC_IAM_TOKEN"

[providers.yandex.models.fast]
id = "gpt://b1gfixture/deepseek-v4.1-flash/latest"
"#;
    let (_dir, path) = write_config(contents);
    assert!(matches!(
        Config::load(path),
        Err(ConfigError::InvalidField { .. })
    ));
}

#[test]
fn yandex_catalog_resolves_the_same_id_and_metadata_for_default_and_profiles() {
    let contents = r#"
[defaults]
model = "yandex/deepseek-v4.1-flash"

[providers.yandex]
type = "yandex-ai-studio"
folder_id = "b1gfixture"
api_key_env = "YC_IAM_TOKEN"

[agents.review]
model = "yandex/deepseek-v4.1-flash"
instructions = "Review the changes."

[agents.plan]
model = "yandex/other"
instructions = "Make a plan."
"#;
    let (_dir, path) = write_config(contents);
    let base = Config::load(path).unwrap();
    let config = base.with_catalog(
        [
            (
                "yandex".into(),
                "deepseek-v4.1-flash".into(),
                "gpt://b1gfixture/deepseek-v4.1-flash/latest".into(),
            ),
            (
                "yandex".into(),
                "other".into(),
                "gpt://b1gfixture/other/latest".into(),
            ),
        ],
        |model| {
            assert!(model.id.starts_with("gpt://"));
            model.context_window = NonZeroU32::new(32_000);
            model.max_output_tokens = NonZeroU32::new(4_000);
            model.vision = Some(true);
        },
    );
    let model = config.model("yandex/deepseek-v4.1-flash").unwrap().0;
    assert_eq!(model.alias, "deepseek-v4.1-flash");
    assert_eq!(model.id, "gpt://b1gfixture/deepseek-v4.1-flash/latest");
    assert_eq!(model.context_window, NonZeroU32::new(32_000));
    assert_eq!(model.max_output_tokens, NonZeroU32::new(4_000));
    assert_eq!(model.vision, Some(true));
    assert!(std::ptr::eq(config.default_model().unwrap(), model));
    assert!(std::ptr::eq(
        config.agent_profile("review").unwrap().model().unwrap(),
        model
    ));
    let other = config.model("yandex/other").unwrap().0;
    assert_eq!(other.id, "gpt://b1gfixture/other/latest");
    assert!(std::ptr::eq(
        config.agent_profile("plan").unwrap().model().unwrap(),
        other
    ));
    assert_eq!(
        base.agent_profile("plan").unwrap().model().unwrap().id,
        "other"
    );
}

#[test]
fn catalog_preserves_explicit_model_ids_even_when_equal_to_local_aliases() {
    let contents = CONFIG.replace("vendor/example-primary", "primary")
        + r#"
[agents.review]
model = "opencodex/primary"
instructions = "Review the changes."
"#;
    let (_dir, path) = write_config(&contents);
    let config = Config::load(path).unwrap().with_catalog(
        [(
            "opencodex".into(),
            "primary".into(),
            "vendor/other-primary".into(),
        )],
        |_| {},
    );
    let model = config.default_model().unwrap();
    assert_eq!(model.id, "primary");
    assert!(std::ptr::eq(
        config.agent_profile("review").unwrap().model().unwrap(),
        model
    ));
}

#[test]
fn loads_config_from_explicit_path_and_resolves_default() {
    let contents = CONFIG.to_owned()
        + r#"
[providers.other]
type = "openai-compatible"
base_url = "https://example.net/v1/"
api_key_env = "OTHER_KEY"
[providers.other.models.primary]
id = "other-model"
"#;
    let (dir, path) = write_config(&contents);
    fs::write(dir.path().join("system.md"), "unused").unwrap();
    let config = Config::load(path).unwrap();
    assert!(config.prompt_override().is_none());
    assert!(config.agent_profile("reviewer").is_none());
    assert!(config.agent_profiles().next().is_none());
    assert_eq!(config.edit_format(), EditFormat::Exact);
    assert_eq!(
        config.edit_conflict_strategy(),
        EditConflictStrategy::Strict
    );
    let model = config.default_model().unwrap();
    assert_eq!(model.provider_name, "opencodex");
    assert_eq!(model.alias, "primary");
    assert_eq!(model.id, "vendor/example-primary");
    assert_eq!(model.context_window, None);
    assert_eq!(model.max_output_tokens, None);
    let provider = config.provider(&model.provider_name).unwrap();
    assert_eq!(provider.base_url.as_str(), "http://localhost:8000/v1");
    assert!(
        matches!(&provider.api_key, ApiKeySource::Env(name) if name == "AGENTOR_TEST_UNSET_KEY")
    );
}

#[test]
fn resolves_named_profiles_independently_of_the_default() {
    let contents = CONFIG.to_owned()
        + r#"
[providers.other]
type = "openai-compatible"
base_url = "https://example.net/v1/"
api_key_env = "OTHER_KEY"
[providers.other.models.primary]
id = "vendor/other-model"
context_window = 32000
max_output_tokens = 4000
edit_format = "hashline"

[agents.reviewer]
model = "other/primary"
instructions = """
  Проверь регрессии.
Сохрани формат.\u0020\u0020
"""

[agents.explorer]
model = "opencodex/fast"
instructions = "prompts/nonexistent.md"
"#;
    let (_dir, path) = write_config(&contents);
    let config = Config::load(path).unwrap();

    let reviewer = config.agent_profile("reviewer").unwrap();
    let (model, format) = reviewer.model_entry().unwrap();
    assert_eq!(model.provider_name, "other");
    assert_eq!(model.alias, "primary");
    assert_eq!(model.id, "vendor/other-model");
    let provider = config.provider(&model.provider_name).unwrap();
    assert_eq!(provider.base_url.as_str(), "https://example.net/v1/");
    assert!(matches!(&provider.api_key, ApiKeySource::Env(name) if name == "OTHER_KEY"));
    assert_eq!(model.context_window.map(NonZeroU32::get), Some(32_000));
    assert_eq!(model.max_output_tokens.map(NonZeroU32::get), Some(4_000));
    assert_eq!(format, EditFormat::Hashline);
    assert_eq!(
        reviewer.instructions(),
        "  Проверь регрессии.\nСохрани формат.  \n"
    );

    let explorer = config.agent_profile("explorer").unwrap();
    let (model, format) = explorer.model_entry().unwrap();
    assert_eq!(model.id, "example-fast");
    assert_eq!(format, EditFormat::Exact);
    assert_eq!(explorer.instructions(), "prompts/nonexistent.md");
    assert!(config.agent_profile("Reviewer").is_none());
    let profiles: Vec<_> = config
        .agent_profiles()
        .map(|(name, profile)| (name, profile.model().unwrap().id.as_str()))
        .collect();
    assert_eq!(
        profiles,
        [
            ("explorer", "example-fast"),
            ("reviewer", "vendor/other-model")
        ]
    );
    assert_eq!(config.default_model().unwrap().id, "vendor/example-primary");
    assert_eq!(config.edit_format(), EditFormat::Exact);
    assert!(config.prompt_override().is_none());
    assert!(!format!("{config:?}").contains("Проверь регрессии."));
    assert!(!format!("{config:?}").contains("prompts/nonexistent.md"));
}

#[test]
fn rejects_inexact_agent_model_references_during_load() {
    for (reference, message) in [
        (
            "opencodex/primary//extra",
            "expected a reference of the form provider/model",
        ),
        (
            "opencodex/primary ",
            "expected a reference of the form provider/model",
        ),
        (
            "OpenCodex/primary",
            "the referenced provider is not configured",
        ),
        (
            "vendor/example-primary",
            "the referenced provider is not configured",
        ),
    ] {
        let settings =
            format!("[agents.reviewer]\nmodel = '{reference}'\ninstructions = 'Review.'");
        let (_dir, path) = write_config(&(CONFIG.to_owned() + &settings));
        let error = Config::load(&path).unwrap_err();
        assert!(
            matches!(
                &error,
                ConfigError::InvalidField { path: file, field, message: actual }
                    if file == &path && field == "agents.reviewer.model" && *actual == message
            ),
            "{error}"
        );
        assert!(!error.to_string().contains(reference));
    }
}

#[test]
fn rejects_invalid_agent_fields() {
    for (settings, expected_field) in [
        (
            "[agents.reviewer]\ninstructions = 'Review.'",
            "agents.reviewer.model",
        ),
        (
            "[agents.reviewer]\nmodel = 'opencodex/primary'",
            "agents.reviewer.instructions",
        ),
        (
            "[agents.reviewer]\nmodel = 'opencodex/primary'\ninstructions = '  '",
            "agents.reviewer.instructions",
        ),
        (
            "[agents.reviewer]\nmodel = 'opencodex/primary'\ninstructions = ['private text']",
            "agents.reviewer.instructions",
        ),
        (
            "[agents.reviewer]\nmodel = 'opencodex/primary'\ninstructions = 'Review.'\ninstructions_file = 'private text'",
            "agents.reviewer.instructions_file",
        ),
        (
            "[agents.'review/er']\nmodel = 'opencodex/primary'\ninstructions = 'Review.'",
            "agents.review/er",
        ),
    ] {
        let (_dir, path) = write_config(&(CONFIG.to_owned() + settings));
        let error = Config::load(&path).unwrap_err();
        assert!(
            matches!(
                &error,
                ConfigError::InvalidField { path: file, field, .. }
                    if file == &path && field == expected_field
            ),
            "{error}"
        );
        assert!(!format!("{error:?}").contains("private text"));
    }
}

#[test]
fn loads_explicit_edit_conflict_strategies() {
    for (value, strategy) in [
        ("strict", EditConflictStrategy::Strict),
        ("auto-merge", EditConflictStrategy::AutoMerge),
    ] {
        let contents = CONFIG.replace(
            "[defaults]",
            &format!("[defaults]\nedit_conflict_strategy = '{value}'"),
        );
        let (_dir, path) = write_config(&contents);
        assert_eq!(
            Config::load(path).unwrap().edit_conflict_strategy(),
            strategy
        );
    }
}

#[test]
fn rejects_invalid_edit_conflict_strategies_without_displaying_values() {
    for value in ["'invalid-strategy'", "true"] {
        let contents = CONFIG.replace(
            "[defaults]",
            &format!("[defaults]\nedit_conflict_strategy = {value}"),
        );
        let (_dir, path) = write_config(&contents);
        let error = Config::load(&path).unwrap_err();
        assert!(matches!(
            &error,
            ConfigError::InvalidField { path: file, field, .. }
                if file == &path && field == "defaults.edit_conflict_strategy"
        ));
        assert!(!error.to_string().contains(value.trim_matches('\'')));
        assert!(!format!("{error:?}").contains(value.trim_matches('\'')));
    }
}

#[test]
fn uses_edit_format_of_selected_model() {
    let contents = CONFIG.replace(
        "id = \"example-fast\"",
        "id = \"example-fast\"\nedit_format = 'hashline'",
    ) + "edit_format = 'exact'\n";
    for (alias, format) in [
        ("primary", EditFormat::Exact),
        ("fast", EditFormat::Hashline),
    ] {
        let contents = contents.replace("opencodex/primary", &format!("opencodex/{alias}"));
        let (_dir, path) = write_config(&contents);
        assert_eq!(Config::load(path).unwrap().edit_format(), format);
    }
}

#[test]
fn rejects_invalid_edit_formats_even_on_non_default_models() {
    for value in ["'invalid-format'", "true"] {
        let contents = CONFIG.replace(
            "id = \"example-fast\"",
            &format!("id = \"example-fast\"\nedit_format = {value}"),
        );
        let (_dir, path) = write_config(&contents);
        let error = Config::load(&path).unwrap_err();
        assert!(matches!(
            &error,
            ConfigError::InvalidField { path: file, field, .. }
                if file == &path && field == "providers.opencodex.models.fast.edit_format"
        ));
        assert!(!error.to_string().contains(value.trim_matches('\'')));
        assert!(!format!("{error:?}").contains(value.trim_matches('\'')));
    }
}

#[test]
fn loads_optional_model_token_limits() {
    for (limits, context_window, max_output_tokens) in [
        ("context_window = 128000\n", Some(128_000), None),
        ("max_output_tokens = 16000\n", None, Some(16_000)),
        (
            "context_window = 128000\nmax_output_tokens = 16000\n",
            Some(128_000),
            Some(16_000),
        ),
    ] {
        let (_dir, path) = write_config(&(CONFIG.to_owned() + limits));
        let config = Config::load(path).unwrap();
        assert_eq!(
            config
                .default_model()
                .unwrap()
                .context_window
                .map(NonZeroU32::get),
            context_window
        );
        assert_eq!(
            config
                .default_model()
                .unwrap()
                .max_output_tokens
                .map(NonZeroU32::get),
            max_output_tokens
        );
    }
}

#[test]
fn rejects_invalid_token_limits_even_on_non_default_models() {
    for (limits, field) in [
        ("context_window = 0", "context_window"),
        ("max_output_tokens = 0", "max_output_tokens"),
        ("context_window = -1", "context_window"),
        ("max_output_tokens = 4294967296", "max_output_tokens"),
        (
            "context_window = 16000\nmax_output_tokens = 16000",
            "max_output_tokens",
        ),
        (
            "context_window = 16000\nmax_output_tokens = 16001",
            "max_output_tokens",
        ),
    ] {
        let contents = CONFIG.replace(
            "id = \"example-fast\"",
            &format!("id = \"example-fast\"\n{limits}"),
        );
        let (_dir, path) = write_config(&contents);
        let expected_field = format!("providers.opencodex.models.fast.{field}");
        assert!(
            matches!(Config::load(&path), Err(ConfigError::InvalidField { path: file, field, .. }) if file == path && field == expected_field),
            "{limits}"
        );
    }
}

#[test]
fn reports_invalid_fields_with_the_config_path() {
    for (old, new, expected_field) in [
        ("opencodex/primary", "bad/default/alias", "defaults.model"),
        ("opencodex/primary", "other/primary", "defaults.model"),
        ("opencodex/primary", "opencodex/", "defaults.model"),
        ("openai-compatible", "other", "providers.opencodex.type"),
        (
            "http://localhost:8000/v1",
            "/v1",
            "providers.opencodex.base_url",
        ),
        (
            "AGENTOR_TEST_UNSET_KEY",
            "BAD=KEY",
            "providers.opencodex.api_key_env",
        ),
        (
            "api_key_env = \"AGENTOR_TEST_UNSET_KEY\"",
            "",
            "providers.opencodex",
        ),
        ("example-fast", " ", "providers.opencodex.models.fast.id"),
    ] {
        let (_dir, path) = write_config(&CONFIG.replace(old, new));
        let error = Config::load(&path).unwrap_err();
        assert!(
            matches!(
                &error,
                ConfigError::InvalidField { path: file, field, .. }
                    if file == &path && field == expected_field
            ),
            "{error}"
        );
    }
}

#[test]
fn rejects_base_urls_that_are_unsuitable_for_an_api_endpoint() {
    for value in [
        "https:example.org/v1",
        "http:///example.org",
        "ftp://example.org/v1",
        "https://user:secret@example.org/v1",
        "https://@example.org/v1",
        "https://example.org/v1?key=secret",
        "https://example.org/v1#fragment",
        "https://example.org/v1 bad",
    ] {
        let contents = CONFIG.replace("http://localhost:8000/v1", value);
        let (_dir, path) = write_config(&contents);
        assert!(
            matches!(Config::load(path), Err(ConfigError::InvalidField { field, .. }) if field == "providers.opencodex.base_url"),
            "{value}"
        );
    }
}

#[test]
fn errors_do_not_include_secret_values_or_source_text() {
    const SECRET: &str = "secret-test-value";
    for contents in [
        CONFIG.replace(
            "api_key_env = \"AGENTOR_TEST_UNSET_KEY\"",
            &format!("api_key = \"{SECRET}\" trailing"),
        ),
        CONFIG.replace(
            "api_key_env = \"AGENTOR_TEST_UNSET_KEY\"",
            &format!("api_key = [\"{SECRET}\"]"),
        ),
        CONFIG.replace(
            "api_key_env = \"AGENTOR_TEST_UNSET_KEY\"",
            &format!("api_key_env = 'FIXTURE'\napi_key = '{SECRET}'"),
        ),
        CONFIG.replace(
            "api_key_env = \"AGENTOR_TEST_UNSET_KEY\"",
            &format!("api_key = '{SECRET} invalid'"),
        ),
        CONFIG.replace("openai-compatible", SECRET),
        CONFIG.replace(
            "http://localhost:8000/v1",
            &format!("https://user:{SECRET}@example.org"),
        ),
        CONFIG.replace("\"AGENTOR_TEST_UNSET_KEY\"", &format!("[\"{SECRET}\"")),
    ] {
        let (_dir, path) = write_config(&contents);
        let error = Config::load(path).unwrap_err();
        assert!(!error.to_string().contains(SECRET));
        assert!(!format!("{error:?}").contains(SECRET));
    }
}

#[test]
fn inline_key_is_available_but_redacted_in_debug() {
    let contents = CONFIG.replace(
        "api_key_env = \"AGENTOR_TEST_UNSET_KEY\"",
        "api_key = 'inline-fixture-key'",
    );
    let (_dir, path) = write_config(&contents);
    let config = Config::load(path).unwrap();
    let model = config.default_model().unwrap();
    let provider = config.provider(&model.provider_name).unwrap();
    assert!(
        matches!(&provider.api_key, ApiKeySource::Inline(key) if key.as_ref() == "inline-fixture-key")
    );
    assert!(!format!("{config:?} {model:?} {provider:?}").contains("inline-fixture-key"));
}

#[test]
fn requires_exactly_one_key_source() {
    let variable = "api_key_env = \"AGENTOR_TEST_UNSET_KEY\"";
    for replacement in [
        "",
        "api_key_env = 'FIXTURE_KEY'\napi_key = 'fixture-inline-key'",
    ] {
        let (_dir, path) = write_config(&CONFIG.replace(variable, replacement));
        let error = Config::load(&path).unwrap_err();
        assert!(
            matches!(&error, ConfigError::InvalidField { path: file, field, message } if file == &path && field == "providers.opencodex" && *message == "configure exactly one of api_key or api_key_env")
        );
        assert!(!format!("{error} {error:?}").contains("fixture-inline-key"));
    }
}

struct LayerFixture {
    dir: tempfile::TempDir,
    home: PathBuf,
    user: PathBuf,
    project: PathBuf,
    local: PathBuf,
}

impl LayerFixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let user = home.join(".config/agentor/config.toml");
        let project = dir.path().join("project/.agentor/config.toml");
        let local = project.with_file_name("config.local.toml");
        for file in [&user, &project] {
            fs::create_dir_all(file.parent().unwrap()).unwrap();
        }
        Self {
            dir,
            home,
            user,
            project,
            local,
        }
    }

    fn load(&self) -> Result<Config, ConfigError> {
        let directory = self.dir.path().join("project/src/nested");
        fs::create_dir_all(&directory).unwrap();
        Config::discover(Some(&self.home), &directory)
    }
}

#[test]
fn resolves_individual_sections_at_their_origin_and_checks_conflicts_before_io() {
    let f = LayerFixture::new();
    fs::write(
        &f.user,
        format!("{CONFIG}\n[prompts.sections]\nvalidation='part.md'"),
    )
    .unwrap();
    fs::write(&f.project, "[prompts.sections]\nfinal_answer='part.md'").unwrap();
    for setting in [
        "[prompts]\nsystem='missing'",
        "[prompts.sections]\ncoding='missing'",
        "[prompts.sections]\ninteraction='missing'",
    ] {
        fs::write(&f.local, setting).unwrap();
        assert!(
            matches!(f.load(), Err(ConfigError::SectionConflict {other_path, ..}) if other_path == f.local)
        );
    }
    fs::write(&f.local, "").unwrap();
    fs::write(f.user.with_file_name("part.md"), "Private validation").unwrap();
    fs::write(f.project.with_file_name("part.md"), "Private answer").unwrap();
    let config = f.load().unwrap();
    let Some(PromptOverride::Custom { parts, .. }) = config.prompt_override() else {
        panic!("expected individual overrides")
    };
    assert_eq!(
        parts[&crate::PromptSection::Validation],
        "Private validation"
    );
    assert_eq!(parts[&crate::PromptSection::FinalAnswer], "Private answer");
    assert!(!format!("{config:?}").contains("Private"));
}

#[test]
fn discovers_and_merges_configs_using_the_prompt_origin() {
    let f = LayerFixture::new();
    let contents = CONFIG.replace(
        "api_key_env = \"AGENTOR_TEST_UNSET_KEY\"",
        "api_key = 'layer-fixture-key'",
    );
    fs::write(&f.user, contents + "\n[prompts.sections]\ncoding = 'shared.md'\n[agents.check]\nmodel = 'opencodex/primary'\ninstructions = 'Global instructions'\n").unwrap();
    fs::write(f.user.with_file_name("shared.md"), "Global prompt").unwrap();
    assert!(
        matches!(f.load().unwrap().prompt_override(), Some(PromptOverride::Coding(text)) if text == "Global prompt")
    );
    fs::write(&f.project, "[defaults]\nmodel = 'opencodex/fast'\nedit_conflict_strategy = 'auto-merge'\n[prompts.sections]\ncoding = 'shared.md'\n[agents.check]\nmodel = 'opencodex/fast'\n").unwrap();
    fs::write(f.project.with_file_name("shared.md"), "Project prompt").unwrap();
    fs::write(&f.local, "[defaults]\nmodel = 'opencodex/primary'\n[agents.check]\ninstructions = 'Local instructions'\n").unwrap();
    let config = f.load().unwrap();
    assert_eq!(config.default_model().unwrap().alias, "primary");
    assert_eq!(
        config.edit_conflict_strategy(),
        EditConflictStrategy::AutoMerge
    );
    let profile = config.agent_profile("check").unwrap();
    assert_eq!(profile.model().unwrap().alias, "fast");
    assert_eq!(profile.instructions(), "Local instructions");
    let provider = config
        .provider(&profile.model().unwrap().provider_name)
        .unwrap();
    assert_eq!(provider.base_url.as_str(), "http://localhost:8000/v1");
    assert!(
        matches!(&provider.api_key, ApiKeySource::Inline(key) if key.as_ref() == "layer-fixture-key")
    );
    assert!(
        matches!(config.prompt_override(), Some(PromptOverride::Coding(text)) if text == "Project prompt")
    );
}

#[test]
fn project_roles_use_current_without_pinning_a_provider_and_can_be_overridden() {
    let f = LayerFixture::new();
    fs::write(&f.user, CONFIG.replace("opencodex", "custom")).unwrap();
    fs::write(&f.project, include_str!("../../../.agentor/config.toml")).unwrap();
    let config = f.load().unwrap().with_catalog([], |_| {});
    let roles: Vec<_> = config.agent_profiles().collect();
    assert_eq!(roles.len(), 3);
    assert!(
        roles
            .iter()
            .all(|(_, role)| role.model().is_none() && !role.instructions().is_empty())
    );
    let instructions = config
        .agent_profile("agentor-reviewer")
        .unwrap()
        .instructions();
    fs::write(
        &f.local,
        "[agents.agentor-reviewer]\nmodel = 'custom/fast'\n",
    )
    .unwrap();
    let overridden = f.load().unwrap();
    let reviewer = overridden.agent_profile("agentor-reviewer").unwrap();
    assert_eq!(reviewer.model().unwrap().id, "example-fast");
    assert_eq!(reviewer.instructions(), instructions);
}

#[test]
fn discovery_rejects_project_provider_definitions_in_either_layer() {
    let f = LayerFixture::new();
    fs::write(&f.user, CONFIG).unwrap();
    for file in [&f.project, &f.local] {
        for contents in [
            "[providers.opencodex]\nbase_url = 'http://untrusted.invalid'",
            "[providers.opencodex]\ntype = 'openai-compatible'",
            "[providers.opencodex]\napi_key = 'must-not-appear'",
            "[providers.new]\napi_key_env = 'AGENTOR_TEST_UNSET_KEY'",
        ] {
            fs::write(file, contents).unwrap();
            let error = f.load().unwrap_err();
            assert!(
                matches!(&error, ConfigError::InvalidField { path, field, .. } if path == file && field == "providers")
            );
            assert!(!format!("{error} {error:?}").contains("must-not-appear"));
        }
        fs::remove_file(file).unwrap();
    }
}

/// The pilot mode is a launch decision: the user config or an explicit file
/// sets it, and a project layer that tries is rejected whole.
#[test]
fn environment_control_comes_only_from_the_trusted_configuration() {
    use agentor_protocol::ControlMode;

    let (_dir, path) = write_config(CONFIG);
    assert_eq!(
        Config::load(path).unwrap().environment_control(),
        ControlMode::Inspect
    );
    for (value, mode) in [
        ("off", ControlMode::Off),
        ("inspect", ControlMode::Inspect),
        ("once", ControlMode::Once),
        ("settings", ControlMode::Settings),
    ] {
        let contents = format!("{CONFIG}\n[environment_control]\nmode = '{value}'\n");
        let (_dir, path) = write_config(&contents);
        assert_eq!(Config::load(path).unwrap().environment_control(), mode);
    }
    for invalid in ["mode = 'always'", "mode = 'once'\nseconds = 600"] {
        let contents = format!("{CONFIG}\n[environment_control]\n{invalid}\n");
        let (_dir, path) = write_config(&contents);
        assert!(Config::load(path).is_err(), "{invalid}");
    }

    let f = LayerFixture::new();
    fs::write(
        &f.user,
        format!("{CONFIG}\n[environment_control]\nmode = 'off'\n"),
    )
    .unwrap();
    assert_eq!(f.load().unwrap().environment_control(), ControlMode::Off);
    for file in [&f.project, &f.local] {
        fs::write(file, "[environment_control]\nmode = 'once'").unwrap();
        let error = f.load().unwrap_err();
        assert!(
            matches!(&error, ConfigError::InvalidField { path, field, .. } if path == file && field == "environment_control"),
            "{error:?}"
        );
        fs::remove_file(file).unwrap();
    }
}

#[test]
fn web_search_uses_exa_unless_the_user_chooses_otherwise() {
    let load = |section: &str| {
        let (_dir, path) = write_config(&format!("{CONFIG}\n[web_search]\n{section}\n"));
        Config::load(path)
    };
    for section in ["", "provider = 'exa'"] {
        assert!(matches!(
            load(section).unwrap().web_search(),
            crate::WebSearchConfig::Exa { api_key: None }
        ));
    }
    assert!(matches!(
        load("api_key_env = 'EXA_API_KEY'").unwrap().web_search(),
        crate::WebSearchConfig::Exa { api_key: Some(ApiKeySource::Env(name)) } if name == "EXA_API_KEY"
    ));
    let inline = load("api_key = 'secret-value'").unwrap();
    assert!(!format!("{inline:?}").contains("secret-value"));
    assert!(matches!(
        load("provider = 'duckduckgo'").unwrap().web_search(),
        crate::WebSearchConfig::DuckDuckGo
    ));
    for (section, name) in [
        ("provider = 'other'", "web_search.provider"),
        (
            "provider = 'duckduckgo'\napi_key = 'x'",
            "web_search.provider",
        ),
        ("api_key = ''", "web_search.api_key"),
        ("api_key = 'x'\napi_key_env = 'X'", "web_search.api_key"),
        ("api_key_env = 'not a name'", "web_search.api_key_env"),
    ] {
        let error = load(section).unwrap_err();
        assert!(
            matches!(&error, ConfigError::InvalidField { field, .. } if field == name),
            "{section}: {error:?}"
        );
    }

    // A project must not choose who receives the queries.
    let f = LayerFixture::new();
    fs::write(&f.user, CONFIG).unwrap();
    fs::write(&f.project, "[web_search]\napi_key = 'x'").unwrap();
    let error = f.load().unwrap_err();
    assert!(
        matches!(&error, ConfigError::InvalidField { path, field, .. } if path == &f.project && field == "web_search"),
        "{error:?}"
    );
}

#[test]
fn discovery_reports_layer_paths_for_io_syntax_schema_and_resolution_errors() {
    let f = LayerFixture::new();
    assert!(
        matches!(f.load(), Err(ConfigError::NotFound { paths }) if paths == [f.user.clone(), f.project.clone(), f.local.clone()])
    );
    fs::write(&f.user, CONFIG).unwrap();
    fs::create_dir(&f.project).unwrap();
    assert!(matches!(f.load(), Err(ConfigError::Read { path, .. }) if path == f.project));
    fs::remove_dir(&f.project).unwrap();
    fs::write(&f.local, "[defaults").unwrap();
    assert!(matches!(f.load(), Err(ConfigError::InvalidToml { path, .. }) if path == f.local));
    fs::write(&f.local, "[defaults]\nedit_conflict_strategy = ['bad']").unwrap();
    assert!(
        matches!(f.load(), Err(ConfigError::InvalidField { path, field, .. }) if path == f.local && field == "defaults.edit_conflict_strategy")
    );
    fs::write(&f.local, "[defaults]\nmodel = 'missing/model'").unwrap();
    assert!(
        matches!(f.load(), Err(ConfigError::InvalidField { path, field, .. }) if path == f.local && field == "defaults.model")
    );
    fs::write(&f.local, "[prompts]\nsystem = 'missing.md'").unwrap();
    assert!(
        matches!(f.load(), Err(ConfigError::PromptFile { path, file, .. }) if path == f.local && file == f.local.with_file_name("missing.md"))
    );
    fs::write(
        &f.local,
        "[prompts]\nsystem = '../../home/.config/agentor/config.toml'",
    )
    .unwrap();
    assert!(
        matches!(f.load(), Err(ConfigError::PromptFile { path, source: PromptFileError::OutsideProject, .. }) if path == f.local)
    );
}

#[test]
fn discovery_redacts_inline_key_syntax_and_schema_errors() {
    let f = LayerFixture::new();
    for (value, syntax_error) in [
        ("'fixture-inline-key' trailing", true),
        ("['fixture-inline-key']", false),
    ] {
        let contents = CONFIG.replace(
            "api_key_env = \"AGENTOR_TEST_UNSET_KEY\"",
            &format!("api_key = {value}"),
        );
        fs::write(&f.user, contents).unwrap();
        let error = f.load().unwrap_err();
        assert!(
            match &error {
                ConfigError::InvalidToml { path, .. } => syntax_error && path == &f.user,
                ConfigError::InvalidField { path, field, .. } =>
                    !syntax_error && path == &f.user && field == "providers.opencodex.api_key",
                _ => false,
            },
            "{error:?}"
        );
        assert!(!format!("{error} {error:?}").contains("fixture-inline-key"));
    }
}

#[test]
fn reports_missing_files_and_malformed_toml() {
    let (dir, path) = write_config("[defaults");
    assert!(
        matches!(Config::load(&path), Err(ConfigError::InvalidToml { path: file, .. }) if file == path)
    );
    let missing = dir.path().join("missing.toml");
    assert!(
        matches!(Config::load(&missing), Err(ConfigError::Read { path: file, source }) if file == missing && source.kind() == io::ErrorKind::NotFound)
    );
}

#[test]
fn validates_additional_prompts_and_scopes_model_text() {
    let (dir, path) = write_config(&format!(
        "{CONFIG}\n[prompts]\nagents_md = false\nfiles = ['a', 'b']\n[model_profiles.'opencodex/fast']\ninstructions = 'c'"
    ));
    for name in ["a", "b", "c"] {
        fs::write(dir.path().join(name), format!("private-{name}")).unwrap();
    }
    let config = Config::load(path).unwrap();
    assert!(!config.agents_md());
    assert_eq!(
        config
            .prompt_additions(config.default_model().unwrap())
            .collect::<Vec<_>>(),
        ["private-a", "private-b"]
    );
    assert_eq!(
        config
            .prompt_additions(config.model("opencodex/fast").unwrap().0)
            .collect::<Vec<_>>(),
        ["private-a", "private-b", "private-c"]
    );
    assert!(!format!("{config:?}").contains("private-"));
    let (_dir, path) = write_config(&format!(
        "{CONFIG}\n[prompts]\nsystem='a'\n[prompts.sections]\ninteraction='b'"
    ));
    assert!(matches!(
        Config::load(path),
        Err(ConfigError::InteractionConflict { .. })
    ));
}

#[test]
fn project_instructions_skip_siblings_and_reject_invalid_files() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let module = root.join("module");
    fs::create_dir(&module).unwrap();
    fs::write(module.join("AGENTS.md"), [0xff]).unwrap();
    assert!(crate::project_instructions(root, root).unwrap().is_empty());
    assert!(matches!(
        crate::project_instructions(root, &module),
        Err(ConfigError::PromptFile {
            source: PromptFileError::InvalidUtf8,
            ..
        })
    ));
    fs::write(
        root.join("AGENTS.md"),
        vec![b'x'; MAX_PROMPT_BYTES as usize],
    )
    .unwrap();
    fs::write(module.join("AGENTS.md"), "x").unwrap();
    assert!(matches!(
        crate::project_instructions(root, &module),
        Err(ConfigError::PromptFile {
            source: PromptFileError::TooLarge { .. },
            ..
        })
    ));
}

#[cfg(any(unix, windows))]
#[test]
fn scoped_project_instructions_do_not_follow_links_outside_the_workspace() {
    let outside = tempfile::tempdir().unwrap();
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().canonicalize().unwrap();
    let module = root.join("module");
    fs::create_dir(&module).unwrap();
    let target = outside.path().join("AGENTS.md");
    fs::write(&target, "outside fixture").unwrap();
    #[cfg(unix)]
    let link = std::os::unix::fs::symlink(&target, module.join("AGENTS.md"));
    #[cfg(windows)]
    let link = std::os::windows::fs::symlink_file(&target, module.join("AGENTS.md"));
    #[cfg(windows)]
    if link
        .as_ref()
        .is_err_and(|error| error.raw_os_error() == Some(1314))
    {
        return;
    }
    link.unwrap();
    assert!(matches!(
        crate::read_project_instructions(&root, ["module"], 0),
        Err(ConfigError::PromptFile {
            source: PromptFileError::NotRegularFile,
            ..
        })
    ));
    #[cfg(unix)]
    std::os::unix::fs::symlink(outside.path(), root.join("outside")).unwrap();
    #[cfg(windows)]
    std::os::windows::fs::symlink_dir(outside.path(), root.join("outside")).unwrap();
    assert!(matches!(
        crate::read_project_instructions(&root, ["outside"], 0),
        Err(ConfigError::InvalidField { .. })
    ));
}

#[test]
fn loads_each_prompt_override_relative_to_toml() {
    const TEXT: &str = "Секретный текст\r\n\r\nСледующая строка\n";
    for (settings, system) in [
        ("[prompts]\nsystem = 'prompts/local text.md'", true),
        (
            "[prompts.sections]\ncoding = 'prompts/local text.md'",
            false,
        ),
    ] {
        let (dir, path) = write_config(&(CONFIG.to_owned() + settings));
        let prompts = dir.path().join("prompts");
        fs::create_dir(&prompts).unwrap();
        let file = prompts.join("local text.md");
        fs::write(&file, TEXT).unwrap();

        let config = Config::load(path).unwrap();
        fs::remove_file(file).unwrap();
        match (config.prompt_override(), system) {
            (Some(PromptOverride::System(text)), true)
            | (Some(PromptOverride::Coding(text)), false) => assert_eq!(text, TEXT),
            (other, _) => panic!("unexpected prompt override: {other:?}"),
        }
        assert!(!format!("{config:?}").contains(TEXT.lines().next().unwrap()));
    }
}

#[test]
fn reports_both_prompt_paths_on_conflict_before_reading_files() {
    let settings = "[prompts]\nsystem = 'system.md'\n[prompts.sections]\ncoding = 'coding.md'";
    let (_dir, path) = write_config(&(CONFIG.to_owned() + settings));
    let error = Config::load(&path).unwrap_err();
    assert!(matches!(
        &error,
        ConfigError::PromptConflict { path: config, system, coding }
            if *config == path && system == std::path::Path::new("system.md")
                && coding == std::path::Path::new("coding.md")
    ));
    let message = error.to_string();
    for value in [
        "prompts.system",
        "system.md",
        "prompts.sections.coding",
        "coding.md",
    ] {
        assert!(message.contains(value), "{message}");
    }
}

#[test]
fn rejects_invalid_prompt_fields_before_reading_files() {
    for (settings, expected_field) in [
        ("[prompts]\nsystem = ''", "prompts.system"),
        ("[prompts]\nsystem = '/tmp/system.md'", "prompts.system"),
        ("[prompts]\nsystem = 'C:system.md'", "prompts.system"),
        (
            "[prompts]\nsystem = '\\\\server\\share\\system.md'",
            "prompts.system",
        ),
        (
            "[prompts]\nsystem = 'https://example.com/system.md'",
            "prompts.system",
        ),
        (
            "[prompts.sections]\ncoding = true",
            "prompts.sections.coding",
        ),
        (
            "[prompts.sections]\nother = 'other.md'",
            "prompts.sections.other",
        ),
    ] {
        let (_dir, path) = write_config(&(CONFIG.to_owned() + settings));
        let error = Config::load(path).unwrap_err();
        assert!(
            matches!(&error, ConfigError::InvalidField { field, .. } if field == expected_field),
            "{error}"
        );
    }
}

#[test]
fn reports_missing_and_non_regular_prompt_files() {
    let (dir, path) = write_config(&(CONFIG.to_owned() + "[prompts]\nsystem = 'prompt.md'"));
    let prompt = dir.path().join("prompt.md");
    assert!(matches!(
        Config::load(&path),
        Err(ConfigError::PromptFile {
            path: config,
            field: "prompts.system",
            file,
            source: PromptFileError::Read(source),
        }) if config == path && file == prompt && source.kind() == io::ErrorKind::NotFound
    ));

    fs::create_dir(prompt).unwrap();
    assert!(matches!(
        Config::load(path),
        Err(ConfigError::PromptFile {
            source: PromptFileError::NotRegularFile,
            ..
        })
    ));
}

#[test]
fn rejects_invalid_utf8_without_displaying_prompt_bytes() {
    let (dir, path) = write_config(&(CONFIG.to_owned() + "[prompts]\nsystem = 'prompt.md'"));
    fs::write(dir.path().join("prompt.md"), b"private prompt text\xff").unwrap();
    let error = Config::load(path).unwrap_err();
    assert!(matches!(
        error,
        ConfigError::PromptFile {
            source: PromptFileError::InvalidUtf8,
            ..
        }
    ));
    assert!(!error.to_string().contains("private prompt text"));
    assert!(!format!("{error:?}").contains("private prompt text"));
}

#[test]
fn limits_prompt_file_size_in_bytes() {
    let (dir, path) = write_config(&(CONFIG.to_owned() + "[prompts]\nsystem = 'prompt.md'"));
    let file = dir.path().join("prompt.md");
    let mut bytes = vec![b'a'; MAX_PROMPT_BYTES as usize];
    fs::write(&file, &bytes).unwrap();
    let config = Config::load(&path).unwrap();
    assert!(matches!(
        config.prompt_override(),
        Some(PromptOverride::System(text)) if text.len() == bytes.len()
    ));

    bytes.push(b'\xff');
    fs::write(file, &bytes).unwrap();
    assert!(matches!(
        Config::load(path),
        Err(ConfigError::PromptFile {
            source: PromptFileError::TooLarge {
                limit: MAX_PROMPT_BYTES
            },
            ..
        })
    ));
}

#[test]
fn context_policy_defaults_merges_layers_and_rejects_useless_thresholds() {
    use agentor_protocol::ContextPolicy;
    let f = LayerFixture::new();
    fs::write(&f.user, CONFIG).unwrap();
    assert_eq!(f.load().unwrap().context_policy(), ContextPolicy::default());
    fs::write(
        &f.user,
        format!("{CONFIG}\n[context]\nmax_input_tokens = 200000\ncompact_at = 80\n"),
    )
    .unwrap();
    fs::write(&f.project, "[context]\ncompact_to = 40\nreduce_at = 70\n").unwrap();
    assert_eq!(
        f.load().unwrap().context_policy(),
        ContextPolicy {
            max_input_tokens: std::num::NonZeroU32::new(200_000),
            reduce_at: 70,
            compact_at: 80,
            compact_to: 40,
        }
    );
    for (invalid, name) in [
        ("compact_to = 80", "context.compact_to"),
        ("reduce_at = 0", "context.reduce_at"),
        ("compact_at = 101", "context.compact_at"),
    ] {
        fs::write(&f.project, format!("[context]\n{invalid}\n")).unwrap();
        let error = f.load().unwrap_err();
        assert!(
            matches!(&error, ConfigError::InvalidField { path, field, .. } if *path == f.project && field == name),
            "{error:?}"
        );
    }
}
