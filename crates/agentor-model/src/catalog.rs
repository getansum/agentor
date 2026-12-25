//! Normalize optional model metadata. Only the connected provider grants availability.
use crate::ReasoningEffort;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{collections::BTreeMap, num::NonZeroU32, time::Duration};

pub type ModelList = BTreeMap<String, ModelMetadata>;

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct ModelMetadata {
    /// Optional display/configuration name for the canonical ID in the list key.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub alias: Option<String>,
    pub window: Option<NonZeroU32>,
    pub max_window: Option<NonZeroU32>,
    pub output: Option<NonZeroU32>,
    pub chat: Option<bool>,
    pub responses: Option<bool>,
    pub tools: Option<bool>,
    pub stream: Option<bool>,
    pub vision: Option<bool>,
    pub reasoning: Option<bool>,
    /// Explicitly advertised effort settings; `None` means the provider did not say.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_efforts: Option<Vec<ReasoningEffort>>,
}

impl ModelMetadata {
    pub fn fill(&mut self, other: &Self) {
        if self.alias.is_none() {
            self.alias.clone_from(&other.alias);
        }
        self.window = self.window.or(other.window);
        self.max_window = self.max_window.or(other.max_window);
        self.output = self.output.or(other.output);
        self.chat = self.chat.or(other.chat);
        self.responses = self.responses.or(other.responses);
        self.stream = self.stream.or(other.stream);
        self.tools = self.tools.or(other.tools);
        self.vision = self.vision.or(other.vision);
        self.reasoning = self.reasoning.or(other.reasoning);
        if self.reasoning_efforts.is_none() {
            self.reasoning_efforts.clone_from(&other.reasoning_efforts);
        }
    }

    pub(crate) fn parse(v: &Value) -> Self {
        let limit = |paths: &[&str]| {
            paths
                .iter()
                .find_map(|p| NonZeroU32::new(u32::try_from(v.pointer(p)?.as_u64()?).ok()?))
        };
        let flag = |key: &str| {
            v[key]
                .as_bool()
                .or_else(|| v["capabilities"][key].as_bool())
        };
        let has = |path: &str, key: &str| {
            v.pointer(path)?
                .as_array()
                .map(|list| list.iter().any(|item| item == key))
        };
        let reasoning_efforts = [
            "/reasoning_efforts",
            "/capabilities/reasoning_effort",
            "/supported_reasoning_levels",
        ]
        .iter()
        .find_map(|p| v.pointer(p)?.as_array())
        .map(|levels| {
            let mut efforts = Vec::new();
            for item in levels {
                let value = item
                    .as_str()
                    .or_else(|| item["value"].as_str())
                    .or_else(|| item["effort"].as_str());
                if let Some(effort) = value.and_then(|s| s.parse().ok())
                    && !efforts.contains(&effort)
                {
                    efforts.push(effort);
                }
            }
            efforts
        });
        Self {
            alias: None,
            max_window: limit(&["/max_context_window"]),
            window: limit(&[
                "/context_window",
                "/context_length",
                // vLLM reports the serving window under this name.
                "/max_model_len",
                "/capabilities/context_length",
                "/top_provider/context_length",
                "/limit/context",
            ]),
            output: limit(&[
                "/max_output_tokens",
                "/capabilities/max_output_tokens",
                "/top_provider/max_completion_tokens",
                "/limit/output",
            ]),
            chat: has("/api_types", "chat_completions"),
            responses: has("/api_types", "responses"),
            stream: flag("supports_streaming"),
            tools: flag("supports_tool_use")
                .or_else(|| has("/supported_parameters", "tools"))
                .or_else(|| v["tool_call"].as_bool()),
            vision: flag("supports_vision").or_else(|| {
                [
                    "/input_modalities",
                    "/capabilities/input_modalities",
                    "/architecture/input_modalities",
                    "/modalities/input",
                ]
                .iter()
                .find_map(|p| has(p, "image"))
            }),
            reasoning: flag("supports_reasoning")
                .or_else(|| flag("supports_reasoning_effort"))
                .or_else(|| v["reasoning"].as_bool())
                .or_else(|| {
                    reasoning_efforts
                        .as_ref()
                        .filter(|levels| !levels.is_empty())
                        .map(|_| true)
                }),
            reasoning_efforts,
        }
    }
}

pub(crate) async fn json(mut response: reqwest::Response) -> Option<Value> {
    if !response.status().is_success() {
        return None;
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.ok()? {
        if bytes.len() + chunk.len() > 32 * 1024 * 1024 {
            return None;
        }
        bytes.extend_from_slice(&chunk);
    }
    serde_json::from_slice(&bytes).ok()
}

pub(crate) fn parse_list(value: &Value) -> Option<ModelList> {
    let rows = value["data"]
        .as_array()
        .or_else(|| value["models"].as_array())?;
    let mut models = ModelList::new();
    for row in rows {
        if (row["slug"].is_string() && row["visibility"].is_string() && row["visibility"] != "list")
            || row["visibility"] == "hide"
            || row["visibility"] == "hidden"
            || row["supported_in_api"] == false
        {
            continue;
        }
        if let Some(id) = row["slug"]
            .as_str()
            .or_else(|| row["id"].as_str())
            .filter(|id| {
                id.split('/')
                    .all(|s| !s.is_empty() && s.trim() == s && !s.chars().any(char::is_control))
            })
        {
            models.insert(id.to_owned(), ModelMetadata::parse(row));
        }
    }
    (rows.is_empty() || !models.is_empty()).then_some(models)
}

/// Only the OpenAI-shaped list grants availability. The Codex-shaped list also
/// includes hidden models, instructions and defaults which must not be imported.
pub(crate) fn apply_opencodex_windows(
    models: &mut ModelList,
    data: &Value,
    catalog: Option<&Value>,
) {
    let windows: BTreeMap<_, _> = catalog
        .and_then(|c| c["models"].as_array())
        .into_iter()
        .flatten()
        .filter_map(|row| Some((row["slug"].as_str()?, ModelMetadata::parse(row))))
        .collect();
    for row in data["data"].as_array().into_iter().flatten() {
        let Some(id) = row["id"].as_str() else {
            continue;
        };
        let Some(model) = models.get_mut(id) else {
            continue;
        };
        let native = row["owned_by"] == "openai" && !id.contains('/');
        let codex = windows.get(id).or_else(|| {
            if native {
                windows.get(id.strip_suffix("--fast")?)
            } else {
                None
            }
        });
        if let Some(codex) = codex {
            model.reasoning = model.reasoning.or(codex.reasoning);
            if model.reasoning_efforts.is_none() {
                model.reasoning_efforts.clone_from(&codex.reasoning_efforts);
            }
        }
        // opencodex mirrors the default tier here for Cursor Max Mode. Never
        // interpret generic providers' price thresholds as token limits.
        let tier = || {
            let overrides = row["pricing"]["overrides"].as_array()?;
            if !native || overrides.len() != 1 {
                return None;
            }
            let n =
                NonZeroU32::new(u32::try_from(overrides[0]["min_prompt_tokens"].as_u64()?).ok()?)?;
            (n < model.window?).then_some(n)
        };
        if let Some(default) = codex.and_then(|m| m.window).or_else(tier) {
            let max = codex.and_then(|m| m.max_window).or(model.window);
            if max.is_none_or(|n| default <= n) {
                model.window = Some(default);
                model.max_window = max.filter(|n| *n > default);
            }
        }
    }
}

/// The public reference index: model metadata by provider, and the API address
/// each provider is served at, where the index names one.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct ReferenceCatalog {
    pub providers: BTreeMap<String, ModelList>,
    /// Provider ID to its API base URL.
    #[serde(default)]
    pub apis: BTreeMap<String, String>,
}

impl ReferenceCatalog {
    /// The provider served at `base_url`: the one whose address is the same, or the
    /// only one on the same host. Several plans of one vendor may share a host.
    pub fn provider_at(&self, base_url: &str) -> Option<&str> {
        let wanted = base_url.trim_end_matches('/');
        let host = |url: &str| reqwest::Url::parse(url).ok()?.host_str().map(str::to_owned);
        if let Some((id, _)) = self
            .apis
            .iter()
            .find(|(_, api)| api.trim_end_matches('/').eq_ignore_ascii_case(wanted))
        {
            return Some(id);
        }
        let wanted = host(base_url)?;
        let mut matches = self
            .apis
            .iter()
            .filter(|(_, api)| host(api).is_some_and(|host| host == wanted));
        let (id, _) = matches.next()?;
        matches.next().is_none().then_some(id.as_str())
    }
}

/// Fetch the public index without sending any local provider names, IDs or headers.
pub async fn load_reference() -> Option<ReferenceCatalog> {
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .ok()?;
    let data = json(
        client
            .get("https://models.dev/api.json")
            .timeout(Duration::from_secs(10))
            .send()
            .await
            .ok()?,
    )
    .await?;
    let mut result = ReferenceCatalog::default();
    for (name, provider) in data.as_object()? {
        if let Some(api) = provider["api"].as_str() {
            result.apis.insert(name.clone(), api.to_owned());
        }
        if let Some(models) = provider["models"].as_object() {
            result.providers.insert(
                name.clone(),
                models
                    .iter()
                    .map(|(id, v)| (id.clone(), ModelMetadata::parse(v)))
                    .collect(),
            );
        }
    }
    (!result.providers.is_empty()).then_some(result)
}
