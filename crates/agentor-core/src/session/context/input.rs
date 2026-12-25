//! Estimate the normalized request, not the provider-specific wire framing.
use std::{borrow::Cow, collections::BTreeMap, sync::Arc};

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

/// Reduced results already sent to the model, by position in the full history.
/// Request-only: the journal keeps the originals.
#[derive(Clone, Default)]
pub(in crate::session) struct Reduction {
    shown: Arc<BTreeMap<usize, String>>,
    /// The input budget `threshold` was derived from.
    available: u64,
    /// Estimated input above which the projection is recomputed.
    threshold: u64,
}

impl Reduction {
    /// Forget messages removed from the end of the history.
    pub(in crate::session) fn truncate(&mut self, len: usize) {
        if self.shown.range(len..).next().is_some() {
            Arc::make_mut(&mut self.shown).split_off(&len);
        }
    }
}

/// The room a projection has and what occupies it besides the projected messages.
#[derive(Clone, Copy)]
pub(super) struct Space<'a> {
    pub available: u64,
    /// Share of `available`, in percent, above which old results are reduced.
    pub reduce_at: u8,
    /// Required messages of the active turn kept outside the projection.
    pub fixed: u64,
    /// Provider state replayed with each projected message.
    pub replay: &'a [u64],
}

impl Space<'_> {
    fn high(&self) -> u64 {
        super::plan::share(self.available, self.reduce_at)
    }

    /// Tokens the projected messages from `start` on bring besides their own text.
    fn extra(&self, start: usize) -> u64 {
        let replay: u64 = self.replay.get(start..).unwrap_or_default().iter().sum();
        self.fixed.saturating_add(replay)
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

    /// Project the conversation for one request. `reduction` holds what earlier
    /// requests already showed in reduced form: it is reused verbatim, so that the
    /// request prefix stays byte-identical, and is recomputed in one step only when
    /// the conversation outgrows its threshold. `offset` is the position of `current`
    /// in the full history.
    pub(super) fn fit<'a>(
        &self,
        envelope: &ModelRequest,
        current: &'a [Message],
        space: Space<'_>,
        active: usize,
        offset: usize,
        reduction: &mut Reduction,
    ) -> serde_json::Result<(Cow<'a, [Message]>, u64)> {
        let available = space.available;
        let base = self.count(envelope)?.saturating_add(space.extra(0));
        // The active turn cannot be dropped, so it alone must fit.
        let active_cost = |projected: &[Message]| -> serde_json::Result<u64> {
            Ok(self
                .required(envelope, &projected[active..])?
                .saturating_add(space.extra(active)))
        };
        // Later turns can be dropped, but this much is always sent.
        let floor = self.count(envelope)?.saturating_add(space.extra(active));
        let plain = presentation::project(current, current.into());
        let mut projected = plain.clone();
        for (index, content) in reduction.shown.range(offset..) {
            if let Some(Message::Tool(_)) = projected.get(index - offset)
                && let Message::Tool(tool) = &mut projected.to_mut()[index - offset]
            {
                tool.content.clone_from(content);
            }
        }
        let mut cost = base.saturating_add(self.messages(&projected)?);
        let high = space.high();
        // The estimate is corrected as the provider reports usage. That must not
        // rewrite results already shown while the conversation still fits.
        let threshold = match reduction.available {
            0 => high,
            known if known == available => reduction.threshold,
            known => {
                let scaled = u128::from(reduction.threshold) * u128::from(available);
                u64::try_from(scaled / u128::from(known)).unwrap_or(u64::MAX)
            }
        };
        let overflow = cost > available && active_cost(&projected)? > available;
        if (cost > threshold || overflow) && floor < available {
            (projected, cost) = self.reduce(base, current, space, active)?;
            let shown = plain
                .iter()
                .zip(projected.iter())
                .enumerate()
                .filter_map(|(index, (plain, shown))| match (plain, shown) {
                    (Message::Tool(plain), Message::Tool(shown))
                        if plain.content != shown.content =>
                    {
                        Some((offset + index, shown.content.clone()))
                    }
                    _ => None,
                })
                .collect();
            // When little can be reduced, let the conversation grow by a step
            // instead of rewriting it on every request.
            let next = cost.saturating_add(available / 12);
            *reduction = Reduction {
                shown: Arc::new(shown),
                available,
                threshold: if cost <= high {
                    high
                } else if cost <= available {
                    next.min(available)
                } else {
                    next
                },
            };
        }
        // History can be dropped by the planner. Only resize if the active turn
        // itself would overflow, and only in this request's projection.
        if cost > available
            && projected[active..]
                .iter()
                .any(|m| !m.image_refs().is_empty())
            && active_cost(&projected)? > available
        {
            let text = base.saturating_add(self.count(&projected[active..])?);
            fit_images(
                &mut projected.to_mut()[active..],
                available.saturating_sub(text),
            );
            cost = base.saturating_add(self.messages(projected.as_ref())?);
        }
        Ok((projected, cost))
    }

    /// Only reduce the outgoing projection. Keep the user, tool calls, answers
    /// to questions and effects intact. Prefer old observations to recent ones.
    fn reduce<'a>(
        &self,
        base: u64,
        current: &'a [Message],
        space: Space<'_>,
        active: usize,
    ) -> serde_json::Result<(Cow<'a, [Message]>, u64)> {
        let available = space.available;
        // Leave headroom for further tool rounds. Keep the request prefix stable
        // between reductions rather than rewriting it for each small addition.
        let target = space.high() / 4 * 3;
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
        freshness::annotate(current, &mut projected);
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
        if cost <= space.high() {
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
        // The page just read is the reason for this request. Without its text the model
        // would skip it or read the same page again, so show as much as fits.
        for (index, message) in current.iter().enumerate().skip(latest) {
            if reduced == 0 || cost >= space.high() {
                break;
            }
            let (Message::Tool(result), Message::Tool(shown)) = (message, &projected[index]) else {
                if let Message::Assistant(assistant) = message {
                    calls = &assistant.tool_calls;
                }
                continue;
            };
            let Some(call) = calls.iter().find(|c| c.id == result.tool_call_id) else {
                continue;
            };
            let free = (space.high() - cost).saturating_add(self.count(&shown.content)?);
            let mut limit = FIRST_LINES;
            while limit >= MIN_FIRST_LINES {
                let Some(page) =
                    presentation::first_lines(call, &result.content, &shown.content, limit)
                else {
                    break;
                };
                if self.count(&page)? <= free {
                    if let Message::Tool(tool) = &mut projected.to_mut()[index] {
                        tool.content = page;
                    }
                    cost = base.saturating_add(self.messages(projected.as_ref())?);
                    break;
                }
                limit /= 2;
            }
        }
        if reduced > 0 {
            agentor_diagnostics::info!(
                event = "turn_context_reduced",
                reduced,
                input_tokens = cost,
                available
            );
        }
        Ok((projected, cost))
    }
}

/// Lines tried first when a page that was just read does not fit, then halved.
const FIRST_LINES: usize = 512;
const MIN_FIRST_LINES: usize = 32;

/// Find the largest common edge fitting the patch budget; small images stay intact.
fn fit_images(messages: &mut [Message], budget: u64) {
    let mut refs = Vec::new();
    for message in messages {
        match message {
            Message::UserMedia { images, .. } | Message::Steering { images, .. } => {
                refs.extend(images.iter_mut())
            }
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
