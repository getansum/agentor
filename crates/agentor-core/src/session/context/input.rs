//! Estimate the normalized request, not the provider-specific wire framing.
use std::borrow::Cow;

use agentor_model::{Message, ModelRequest};
use serde::Serialize;

pub(super) struct Counter(Option<&'static tiktoken_rs::CoreBPE>);

impl Counter {
    pub(super) fn new(model: &str) -> Self {
        let model = model.rsplit('/').next().unwrap_or(model);
        // New GPT aliases may precede the tokenizer's model table. Do not
        // silently apply the OpenAI vocabulary to unrelated providers.
        Self(tiktoken_rs::bpe_for_model(model).ok().or_else(|| {
            model
                .starts_with("gpt-6")
                .then(tiktoken_rs::o200k_base_singleton)
        }))
    }

    pub(super) fn count(&self, value: &(impl Serialize + ?Sized)) -> serde_json::Result<u64> {
        let json = serde_json::to_string(value)?;
        Ok(self.0.map_or(json.len(), |bpe| bpe.count_ordinary(&json)) as u64)
    }

    pub(super) fn required(
        &self,
        envelope: &ModelRequest,
        current: &[Message],
    ) -> serde_json::Result<u64> {
        Ok(self.count(envelope)?.saturating_add(self.count(current)?))
    }

    /// Only reduce the outgoing projection. Keep the user, tool calls, answers
    /// to questions and effects intact. Prefer old observations to recent ones.
    pub(super) fn fit<'a>(
        &self,
        envelope: &ModelRequest,
        current: &'a [Message],
        available: u64,
    ) -> serde_json::Result<(Cow<'a, [Message]>, u64)> {
        let base = self.count(envelope)?;
        let mut cost = base.saturating_add(self.count(current)?);
        // Leave headroom for further tool rounds. Keep the request prefix stable
        // between reductions rather than rewriting it for each small addition.
        let target = available / 2;
        let mut projected = Cow::Borrowed(current);
        let active = super::last_turn_start(current);
        let latest = recent_batches(current, active, 1);
        // Only the latest identical observation needs its full payload. Preserve
        // tool pairing, fresh edit handles, and the complete durable transcript.
        let mut seen = std::collections::HashSet::new();
        let mut duplicates = Vec::new();
        let mut calls = &[][..];
        for (index, message) in current.iter().enumerate().skip(active) {
            match message {
                Message::Assistant(a) => calls = &a.tool_calls,
                Message::Tool(t) if t.content.len() > 512 => {
                    if let Some(c) = calls.iter().find(|c| {
                        c.id == t.tool_call_id && matches!(c.name.as_str(), "read" | "read_batch")
                    }) {
                        duplicates.push((
                            index,
                            c.name.as_str(),
                            serde_json::to_string(&c.arguments)?,
                            &t.content,
                        ));
                    }
                }
                _ => (),
            }
        }
        let mut omitted = 0;
        for (index, name, args, content) in duplicates.into_iter().rev() {
            if !seen.insert((name, args, content))
                && index < latest
                && let Message::Tool(t) = &mut projected.to_mut()[index]
            {
                t.content = r#"{"output_omitted":true,"duplicate_of_later_read":true}"#.into();
                omitted += 1;
            }
        }
        if omitted > 0 {
            let old = cost;
            cost = base.saturating_add(self.count(projected.as_ref())?);
            tracing::debug!(
                event = "duplicate_reads_collapsed",
                omitted,
                saved_tokens = old.saturating_sub(cost)
            );
        }
        if cost <= available - available / 3 || base >= available {
            return Ok((projected, cost));
        }
        let mut calls = &[][..];
        let mut saved = 0u64;
        let mut reduced = 0;
        let last_batch = latest;
        let recent = recent_batches(current, active, 8);
        for (index, message) in current.iter().enumerate() {
            if (index == last_batch || index == recent) && reduced > 0 {
                cost = base.saturating_add(self.count(projected.as_ref())?);
                saved = 0;
            }
            if index >= recent && cost <= available {
                break;
            }
            let result = match message {
                Message::Assistant(a) => {
                    calls = &a.tool_calls;
                    continue;
                }
                Message::Tool(result)
                    if result.content.len() > 512
                        && matches!(&projected[index],Message::Tool(t) if t.content.len()>512) =>
                {
                    result
                }
                _ => continue,
            };
            let Some(call) = calls.iter().find(|c| c.id == result.tool_call_id) else {
                continue;
            };
            let text = match call.name.as_str() {
                "read" | "read_batch" | "agent_diff" | "glob" | "grep" | "symbols"
                | "project_map" | "process_output" | "process_wait" | "shell" | "exec" => {
                    &result.content
                }
                _ => continue,
            };
            let mut summary = serde_json::json!({"output_omitted":true,"original_bytes":text.len(),"note":"Earlier output shortened. Re-read files if needed; do not repeat side effects."});
            if let Ok(value) = serde_json::from_str::<serde_json::Value>(text) {
                for key in [
                    "path",
                    "success",
                    "exit_code",
                    "id",
                    "status",
                    "error",
                    "total",
                    "truncated",
                ] {
                    if let Some(field) = value.get(key)
                        && field.to_string().len() <= 128
                    {
                        summary[key] = field.clone();
                    }
                }
            }
            let replacement = summary.to_string();
            let gain = self.count(text)?.saturating_sub(self.count(&replacement)?);
            if gain == 0 {
                continue;
            }
            if let Message::Tool(tool) = &mut projected.to_mut()[index] {
                tool.content = replacement;
            }
            reduced += 1;
            saved += gain;
            if cost.saturating_sub(saved) <= target {
                cost = base.saturating_add(self.count(projected.as_ref())?);
                saved = 0;
                if cost <= target {
                    break;
                }
            }
        }
        if saved != 0 {
            cost = base.saturating_add(self.count(projected.as_ref())?);
        }
        if reduced > 0 {
            tracing::info!(
                event = "turn_context_reduced",
                reduced,
                input_tokens = cost,
                available
            );
        }
        Ok((projected, cost))
    }
}

fn recent_batches(messages: &[Message], active: usize, count: usize) -> usize {
    messages
        .iter()
        .enumerate()
        .skip(active)
        .rev()
        .filter(|(_, m)| matches!(m, Message::Assistant(_)))
        .nth(count - 1)
        .map_or(active, |(i, _)| i)
}
