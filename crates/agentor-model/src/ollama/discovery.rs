use std::{num::NonZeroU32, time::Duration};

use futures_util::{StreamExt, stream};
use serde_json::{Value, json};

use super::{Ollama, read_body};
use crate::{ModelList, ModelMetadata};

const TAG_LIMIT: usize = 4 * 1024 * 1024;
const SHOW_LIMIT: usize = 1024 * 1024;
const MAX_SHOWS: usize = 32;
const SHOW_PARALLELISM: usize = 4;
const IO_TIMEOUT: Duration = Duration::from_secs(3);
const SHOW_BUDGET: Duration = Duration::from_secs(4);

pub(super) async fn list(provider: &Ollama) -> Option<ModelList> {
    let data = tokio::time::timeout(IO_TIMEOUT, async {
        let response = provider
            .send(provider.client.get(provider.endpoint("tags")))
            .await
            .ok()?;
        let response = response.error_for_status().ok()?;
        if !response.status().is_success() {
            return None;
        }
        serde_json::from_slice::<Value>(&read_body(response, TAG_LIMIT).await?).ok()
    })
    .await
    .ok()??;
    let rows = data["models"].as_array()?;
    let mut models: ModelList = rows
        .iter()
        .filter_map(|row| {
            let name = row["model"]
                .as_str()
                .filter(|s| !s.is_empty())
                .or_else(|| row["name"].as_str())?;
            if !name.split('/').all(|part| {
                !part.is_empty() && part.trim() == part && !part.chars().any(char::is_control)
            }) {
                return None;
            }
            Some((name.to_owned(), metadata(row)))
        })
        .collect();
    if !rows.is_empty() && models.is_empty() {
        return None;
    }

    // Names remain available if details are missing, oversized or slow.
    let names: Vec<_> = models
        .iter()
        .filter(|(_, meta)| meta.chat != Some(false))
        .take(MAX_SHOWS)
        .map(|(name, _)| name.clone())
        .collect();
    let mut details = stream::iter(names)
        .map(|name| async move {
            let extra = tokio::time::timeout(IO_TIMEOUT, show(provider, &name))
                .await
                .ok()
                .flatten();
            (name, extra)
        })
        .buffer_unordered(SHOW_PARALLELISM);
    let deadline = tokio::time::Instant::now() + SHOW_BUDGET;
    while let Ok(Some((name, extra))) = tokio::time::timeout_at(deadline, details.next()).await {
        if let (Some(model), Some(mut extra)) = (models.get_mut(&name), extra) {
            extra.fill(model);
            if let Some(window) = extra.window {
                // An explicitly reported service limit wins if the layers disagree.
                extra.max_window = extra.max_window.filter(|max| *max >= window);
            }
            *model = extra;
        }
    }
    Some(models)
}

async fn show(provider: &Ollama, name: &str) -> Option<ModelMetadata> {
    let response = provider
        .send(
            provider
                .client
                .post(provider.endpoint("show"))
                // `name` is the legacy alias; both carry exactly the tag returned by this server.
                .json(&json!({"model": name, "name": name, "verbose": false})),
        )
        .await
        .ok()?;
    if !response.status().is_success() {
        return None;
    }
    let value: Value = serde_json::from_slice(&read_body(response, SHOW_LIMIT).await?).ok()?;
    Some(metadata(&value))
}

fn metadata(row: &Value) -> ModelMetadata {
    let has = |feature: &str| {
        row["capabilities"]
            .as_array()
            .filter(|caps| !caps.is_empty() && caps.iter().all(Value::is_string))
            .map(|caps| caps.iter().any(|cap| cap == feature))
    };
    let window = nonzero(&row["serving_context_length"]);
    let info = &row["model_info"];
    let max_window = info["general.architecture"]
        .as_str()
        .and_then(|arch| nonzero(&info[format!("{arch}.context_length")]))
        .or_else(|| nonzero(&row["details"]["context_length"]))
        .filter(|max| window.is_none_or(|window| *max >= window));
    let chat = has("completion");
    let reasoning = has("thinking");
    let reasoning_efforts = row["thinking"]["values"]
        .as_array()
        .map(|values| {
            let mut efforts = Vec::new();
            for value in values {
                let effort = if value == false && values.iter().any(|v| v != false) {
                    Some(crate::ReasoningEffort::None)
                } else {
                    value.as_str().and_then(|s| s.parse().ok())
                };
                if let Some(effort) = effort
                    && !efforts.contains(&effort)
                {
                    efforts.push(effort);
                }
            }
            efforts
        })
        .or_else(|| (reasoning == Some(false)).then(Vec::new));
    ModelMetadata {
        window,
        max_window,
        chat,
        stream: chat,
        responses: Some(false),
        tools: has("tools"),
        vision: has("vision"),
        reasoning,
        reasoning_efforts,
        ..Default::default()
    }
}

fn nonzero(value: &Value) -> Option<NonZeroU32> {
    NonZeroU32::new(value.as_u64()?.try_into().ok()?)
}
