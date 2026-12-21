//! Estimate the normalized request, not the provider-specific wire framing.
use std::borrow::Cow;

use agentor_model::{Message, ModelRequest};
use serde::Serialize;

mod duplicates;
mod freshness;
mod reads;

pub(super) mod presentation;

#[cfg(test)]
mod counter_tests {
    use super::Counter;

    #[test]
    fn fallback_uses_o200k_without_margin() {
        for value in [
            "a",
            "hello world",
            "Привет, 世界!",
            "a long example with punctuation.",
        ] {
            let json = serde_json::to_string(value).unwrap();
            let tokens = tiktoken_rs::o200k_base_singleton().count_ordinary(&json) as u64;
            assert_eq!(
                Counter::new("provider/unknown-family")
                    .count(value)
                    .unwrap(),
                tokens
            );
            assert_eq!(
                Counter::new("provider/gpt-6-future").count(value).unwrap(),
                tokens
            );
        }
    }

    #[test]
    fn known_model_uses_its_tokenizer_without_margin() {
        let value = "Hello, 世界!";
        let json = serde_json::to_string(value).unwrap();
        let tokens = tiktoken_rs::bpe_for_model("gpt-4")
            .unwrap()
            .count_ordinary(&json) as u64;
        assert_eq!(Counter::new("provider/gpt-4").count(value).unwrap(), tokens);
    }
}

pub(super) struct Counter(&'static tiktoken_rs::CoreBPE);

impl Counter {
    pub(super) fn new(model: &str) -> Self {
        let model = model.rsplit('/').next().unwrap_or(model);
        Self(
            tiktoken_rs::bpe_for_model(model)
                .unwrap_or_else(|_| tiktoken_rs::o200k_base_singleton()),
        )
    }

    pub(super) fn count(&self, value: &(impl Serialize + ?Sized)) -> serde_json::Result<u64> {
        let json = serde_json::to_string(value)?;
        Ok(self.0.count_ordinary(&json) as u64)
    }

    pub(super) fn messages(&self, messages: &[Message]) -> serde_json::Result<u64> {
        let mut cost = self.count(messages)?;
        for message in messages {
            for image in message.image_refs().iter() {
                cost = cost.saturating_add(image.estimated_tokens());
            }
        }
        Ok(cost)
    }
    pub(super) fn required(
        &self,
        envelope: &ModelRequest,
        current: &[Message],
    ) -> serde_json::Result<u64> {
        let mut cost = self
            .count(envelope)?
            .saturating_add(self.messages(current)?);
        for message in &envelope.messages {
            for image in message.image_refs().iter() {
                cost = cost.saturating_add(image.estimated_tokens());
            }
        }
        Ok(cost)
    }

    /// Only reduce the outgoing projection. Keep the user, tool calls, answers
    /// to questions and effects intact. Prefer old observations to recent ones.
    pub(super) fn fit<'a>(
        &self,
        envelope: &ModelRequest,
        current: &'a [Message],
        available: u64,
        active: usize,
    ) -> serde_json::Result<(Cow<'a, [Message]>, u64)> {
        let base = self.count(envelope)?;
        // Leave headroom for further tool rounds. Keep the request prefix stable
        // between reductions rather than rewriting it for each small addition.
        let target = available / 2;
        let mut projected = Cow::Borrowed(current);
        let latest = recent_batches(current, active, 1);
        let started = std::time::Instant::now();
        let reads = reads::project(current, latest);
        if reads.examined_lines != 0 {
            agentor_diagnostics::debug!(
                event = "read_projection",
                examined_lines = reads.examined_lines,
                omitted_lines = reads.omitted_lines,
                saved_json_bytes = reads.removed_bytes,
                elapsed_us = started.elapsed().as_micros() as u64,
            );
        }
        for (index, replacement) in reads.replacements {
            if let Message::Tool(tool) = &mut projected.to_mut()[index] {
                tool.content = replacement;
            }
        }
        let mut projected = presentation::project(current, projected);
        // Only reference a later result if the entire active turn fits intact.
        // Otherwise let the pressure reducer work from the unreferenced originals.
        let replacements = duplicates::project(&current[active..], latest - active);
        if !replacements.is_empty() {
            let mut originals = Vec::with_capacity(replacements.len());
            for (index, content) in replacements {
                if let Message::Tool(tool) = &mut projected.to_mut()[active + index] {
                    originals.push((
                        active + index,
                        std::mem::replace(&mut tool.content, content),
                    ));
                }
            }
            let cost = base.saturating_add(self.messages(&projected)?);
            if cost <= available {
                agentor_diagnostics::debug!(
                    event = "duplicate_outputs_collapsed",
                    omitted = originals.len()
                );
                return Ok((projected, cost));
            }
            for (index, content) in originals {
                if let Message::Tool(tool) = &mut projected.to_mut()[index] {
                    tool.content = content;
                }
            }
        }
        let mut cost = base.saturating_add(self.messages(projected.as_ref())?);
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
                cost = base.saturating_add(self.messages(projected.as_ref())?);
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
            let Message::Tool(shown) = &projected[index] else {
                continue;
            };
            let Some(replacement) = presentation::shorten(call, &result.content, &shown.content)
            else {
                continue;
            };
            let gain = self
                .count(&shown.content)?
                .saturating_sub(self.count(&replacement)?);
            if gain == 0 {
                continue;
            }
            if let Message::Tool(tool) = &mut projected.to_mut()[index] {
                tool.content = replacement;
            }
            reduced += 1;
            saved += gain;
            if cost.saturating_sub(saved) <= target {
                cost = base.saturating_add(self.messages(projected.as_ref())?);
                saved = 0;
                if cost <= target {
                    break;
                }
            }
        }
        if saved != 0 {
            cost = base.saturating_add(self.messages(projected.as_ref())?);
        }
        if reduced > 0 {
            agentor_diagnostics::info!(
                event = "turn_context_reduced",
                reduced,
                input_tokens = cost,
                available
            );
        }
        // History can be dropped by the planner. Only resize if the active turn
        // itself would overflow, and only in this request's projection.
        if cost > available
            && projected[active..]
                .iter()
                .any(|m| !m.image_refs().is_empty())
            && self.required(envelope, &projected[active..])? > available
        {
            let text = self
                .count(envelope)?
                .saturating_add(self.count(&projected[active..])?);
            fit_images(
                &mut projected.to_mut()[active..],
                available.saturating_sub(text),
            );
            cost = base.saturating_add(self.messages(projected.as_ref())?);
        }
        Ok((projected, cost))
    }
}

/// Find the largest common edge fitting the patch budget; small images stay intact.
fn fit_images(messages: &mut [Message], budget: u64) {
    let mut refs = Vec::new();
    for message in messages {
        match message {
            Message::UserMedia { images, .. } => refs.extend(images.iter_mut()),
            Message::Tool(tool) => refs.extend(tool.images.iter_mut()),
            _ => {}
        }
    }
    let mut high = refs
        .iter()
        .map(|i| i.width.max(i.height))
        .max()
        .unwrap_or(1);
    let mut low = 1;
    while low < high {
        let mid = low + (high - low).div_ceil(2);
        let mut cost = 0u64;
        for image in &mut refs {
            image.render_edge = Some(mid);
            cost = cost.saturating_add(image.estimated_tokens());
        }
        if cost > budget {
            high = mid - 1
        } else {
            low = mid
        }
    }
    for image in refs {
        image.render_edge = (low < image.width.max(image.height)).then_some(low);
    }
}

#[cfg(test)]
#[test]
fn image_budget_preserves_small_images_and_journal() -> Result<(), serde_json::Error> {
    let image = |width, height| agentor_model::ImageRef {
        width,
        height,
        mime: "image/png".into(),
        digest: "test".into(),
        render_edge: None,
    };
    let mut messages = [Message::UserMedia {
        content: "compare".into(),
        images: vec![image(6400, 3200), image(20, 20)],
    }];
    let journal = serde_json::to_string(&messages)?;
    fit_images(&mut messages, 201);
    let refs = messages[0].image_refs();
    assert_eq!(refs[0].dimensions(), (640, 320));
    assert_eq!(refs[1].render_edge, None);
    assert_eq!(serde_json::to_string(&messages)?, journal);
    Ok(())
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
