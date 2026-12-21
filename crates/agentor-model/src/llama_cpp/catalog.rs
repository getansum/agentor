use std::num::NonZeroU32;

use serde_json::Value;

use crate::{ModelList, ModelMetadata};

pub(super) fn parse_models(value: &Value) -> Option<ModelList> {
    // The parallel `models` array is an Ollama compatibility shim, not the
    // authoritative list. In particular, it cannot establish availability.
    let rows = value["data"].as_array()?;
    let mut models = ModelList::new();
    for row in rows {
        let Some(id) = row["id"].as_str().filter(|id| {
            id.split('/').all(|part| {
                !part.is_empty() && part.trim() == part && !part.chars().any(char::is_control)
            })
        }) else {
            continue;
        };
        let mut model = ModelMetadata::parse(row);
        // n_ctx_train is a training property, not a usable server window.
        model.window = model.window.or_else(|| count(&row["meta"]["n_ctx"]));
        if let Some(outputs) = row["architecture"]["output_modalities"].as_array() {
            let chat = outputs.iter().any(|modality| modality == "text");
            model.chat = Some(chat);
            model.stream = Some(chat);
        }
        models.insert(id.to_owned(), model);
    }
    (rows.is_empty() || !models.is_empty()).then_some(models)
}

pub(super) fn apply_props(models: &mut ModelList, props: &Value) {
    // Unqualified router /props returns placeholders. Qualifying that request
    // with a model can start a router child, so never do it as part of discovery.
    if props["role"] == "router" {
        return;
    }
    let Some(model) = props["model_alias"]
        .as_str()
        .and_then(|id| models.get_mut(id))
    else {
        return;
    };
    model.window = model
        .window
        .or_else(|| count(&props["default_generation_settings"]["n_ctx"]));
    model.vision = model
        .vision
        .or_else(|| props["modalities"]["vision"].as_bool());
    let caps = &props["chat_template_caps"];
    if let Some(levels) = caps["reasoning_effort_levels"].as_array() {
        let rejected = caps["reasoning_effort_rejected"].as_array();
        let mut efforts = Vec::new();
        for level in levels {
            if !rejected.is_some_and(|list| list.contains(level))
                && let Some(effort) = level.as_str().and_then(|s| s.parse().ok())
                && !efforts.contains(&effort)
            {
                efforts.push(effort);
            }
        }
        model.reasoning_efforts = Some(efforts);
    }
    // Native template support is useful evidence. Lack of it isn't a reliable
    // negative because llama-server can fall back to generic tool formatting.
    if caps["supports_tools"] == true && caps["supports_tool_calls"] == true {
        model.tools = model.tools.or(Some(true));
    }
}

fn count(value: &Value) -> Option<NonZeroU32> {
    NonZeroU32::new(value.as_u64()?.try_into().ok()?)
}
