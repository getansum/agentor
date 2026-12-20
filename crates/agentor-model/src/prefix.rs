//! Turn-local measurements. Never log payloads, tool names or fingerprints.
use crate::{ModelEvent, ModelRequest, ModelStream, StreamExt};
use futures_util::stream::poll_fn;
use std::cell::RefCell;

tokio::task_local! {
    static SAMPLE: RefCell<Option<Sample>>;
}

/// One tracker per turn, not per provider (which may serve concurrent sessions).
#[derive(Default)]
pub struct PrefixTracker {
    previous: Option<Sample>,
}

struct Sample {
    json: Vec<u8>,
    model: String,
    responses: bool,
    instructions: u64,
    tools: Vec<(u64, u64)>,
}

fn fingerprint(value: impl std::hash::Hash) -> u64 {
    use std::hash::BuildHasher;
    static KEYS: std::sync::LazyLock<std::hash::RandomState> =
        std::sync::LazyLock::new(Default::default);
    KEYS.hash_one(value)
}

pub(crate) fn capture(request: &ModelRequest, json: &[u8], responses: bool) {
    let _ = SAMPLE.try_with(|slot| {
        // Skip large/media bodies instead of keeping an unbounded extra copy.
        *slot.borrow_mut() =
            (json.len() <= 1024 * 1024 && request.images.is_empty()).then(|| Sample {
                json: json.to_vec(),
                model: request.model.clone(),
                responses,
                instructions: fingerprint(&request.instructions),
                tools: request
                    .tools
                    .iter()
                    .map(|tool| {
                        (
                            fingerprint(&tool.name),
                            fingerprint(serde_json::to_vec(tool).ok()),
                        )
                    })
                    .collect(),
            });
    });
}

impl Sample {
    fn tools_change(&self, previous: &Self) -> &'static str {
        if self.tools == previous.tools {
            return "stable";
        }
        let mut before: Vec<_> = previous.tools.iter().map(|t| t.0).collect();
        let mut after: Vec<_> = self.tools.iter().map(|t| t.0).collect();
        if before == after {
            return "definitions";
        }
        before.sort_unstable();
        after.sort_unstable();
        if before == after {
            "order"
        } else {
            "selection"
        }
    }

    fn shared(&self, previous: &Self) -> usize {
        self.json
            .iter()
            .zip(&previous.json)
            .take_while(|(a, b)| a == b)
            .count()
    }
}

impl PrefixTracker {
    /// Observe only the main stream until its first data event. Retries overwrite
    /// the pending sample; rejection/cancellation never installs it as a baseline.
    pub fn observe<'a>(
        &'a mut self,
        mut stream: ModelStream,
    ) -> impl futures_util::Stream<Item = Result<ModelEvent, crate::ModelError>> + Unpin + 'a {
        let mut pending = None;
        let mut observing = agentor_diagnostics::enabled!(target: "agentor_diagnostics", agentor_diagnostics::Level::DEBUG);
        poll_fn(move |cx| {
            if !observing {
                return stream.poll_next_unpin(cx);
            }
            let (poll, sample) = SAMPLE.sync_scope(RefCell::new(pending.take()), || {
                let poll = stream.poll_next_unpin(cx);
                (poll, SAMPLE.with(RefCell::take))
            });
            pending = sample;
            if let std::task::Poll::Ready(Some(Ok(event))) = &poll
                && !matches!(
                    event,
                    ModelEvent::Waiting { .. } | ModelEvent::Retrying { .. }
                )
            {
                observing = false;
                self.record(pending.take());
            }
            poll
        })
    }

    fn record(&mut self, sample: Option<Sample>) {
        if let Some(current) = &sample {
            let previous = self
                .previous
                .as_ref()
                .filter(|p| p.model == current.model && p.responses == current.responses);
            agentor_diagnostics::debug!(
                event = "request_prefix",
                adapter = if current.responses {
                    "responses"
                } else {
                    "chat"
                },
                body_bytes = current.json.len(),
                previous_bytes = previous.map(|p| p.json.len()),
                shared_bytes = previous.map(|p| current.shared(p)),
                tools_change = previous.map(|p| current.tools_change(p)),
                instructions_changed = previous.map(|p| p.instructions != current.instructions)
            );
        }
        self.previous = sample;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compares_exact_bytes_and_distinguishes_tool_changes() {
        let a = Sample {
            json: b"abc".to_vec(),
            model: String::new(),
            responses: false,
            instructions: 0,
            tools: vec![(1, 2), (3, 4)],
        };
        let mut b = Sample {
            json: b"abd".to_vec(),
            model: String::new(),
            responses: false,
            instructions: 1,
            tools: a.tools.clone(),
        };
        assert_eq!(b.shared(&a), 2);
        assert_eq!(b.tools_change(&a), "stable");
        b.tools.reverse();
        assert_eq!(b.tools_change(&a), "order");
        b.tools.reverse();
        b.tools[0].1 += 1;
        assert_eq!(b.tools_change(&a), "definitions");
        b.tools.pop();
        assert_eq!(b.tools_change(&a), "selection");
    }
}
