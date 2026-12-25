//! OpenRouter reasoning blocks. Models with signed or encrypted reasoning expect the
//! blocks of a tool request back, unmodified and in order, with the next request. They
//! arrive in stream fragments, travel with the conversation as a [`Continuation`] and
//! never become part of the assistant message or the portable transcript.
use serde_json::Value;

use crate::{Continuation, ModelError};

/// Kind of the [`Continuation`] entries that hold `reasoning_details`.
const KIND: &str = "openrouter/reasoning-details/v1";

/// Fields that grow across the fragments of one block; the rest arrive whole.
const STREAMED: [&str; 3] = ["text", "summary", "data"];
const MAX_BYTES: usize = 1024 * 1024;

/// The blocks of one answer, assembled from stream fragments.
#[derive(Default)]
pub(super) struct Details {
    blocks: Vec<Value>,
    bytes: usize,
}

impl Details {
    /// Add the fragments of one stream frame. A fragment continues the block of the
    /// same `index` and `type`; any other starts a block.
    pub(super) fn extend(&mut self, fragments: Vec<Value>) -> Result<(), ModelError> {
        for fragment in fragments {
            let Value::Object(fields) = fragment else {
                continue;
            };
            self.bytes = self
                .bytes
                .checked_add(
                    fields
                        .values()
                        .map(|v| v.as_str().map_or(8, str::len))
                        .sum(),
                )
                .filter(|bytes| *bytes <= MAX_BYTES)
                .ok_or(ModelError::InvalidStream)?;
            let block = fields
                .get("index")
                .filter(|index| !index.is_null())
                .and_then(|index| {
                    self.blocks
                        .iter_mut()
                        .find(|block| block["index"] == *index && block["type"] == fields["type"])
                });
            let Some(Value::Object(block)) = block else {
                self.blocks.push(Value::Object(fields));
                continue;
            };
            for (key, value) in fields {
                match (block.get_mut(&key), value) {
                    (Some(Value::String(whole)), Value::String(part))
                        if STREAMED.contains(&key.as_str()) =>
                    {
                        whole.push_str(&part);
                    }
                    (_, Value::Null) => {}
                    (_, value) => {
                        block.insert(key, value);
                    }
                }
            }
        }
        Ok(())
    }

    /// The provider state of the answer, if it reasoned in blocks at all.
    pub(super) fn into_continuation(self, model: &str) -> Option<Continuation> {
        (!self.blocks.is_empty()).then(|| Continuation {
            kind: KIND.to_owned(),
            state: serde_json::json!({ "model": model, "details": self.blocks }),
        })
    }
}

/// The blocks an entry holds for `model`, or `None` when it belongs to another
/// adapter or model.
pub(super) fn stored<'a>(entry: &'a Continuation, model: &str) -> Option<&'a Value> {
    (entry.kind == KIND && entry.state["model"].as_str() == Some(model))
        .then(|| entry.state.get("details"))
        .flatten()
        .filter(|details| details.is_array())
}

/// Size of the reasoning in the stored blocks, without their signatures.
pub(super) fn replayed_bytes(entry: &Continuation, model: &str) -> u64 {
    stored(entry, model)
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .map(|block| {
            super::text_bytes(&block["text"])
                + super::text_bytes(&block["summary"])
                + super::decrypted_bytes(&block["data"])
        })
        .sum()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn fragments_assemble_into_whole_blocks_in_order() {
        let mut details = Details::default();
        details
            .extend(vec![
                json!({"type":"reasoning.text","index":0,"text":"Let me ","signature":null,"format":"anthropic-claude-v1"}),
            ])
            .unwrap();
        details
            .extend(vec![
                json!({"type":"reasoning.text","index":0,"text":"think.","signature":"sig"}),
                json!({"type":"reasoning.encrypted","index":1,"data":"opa","id":"r1"}),
            ])
            .unwrap();
        details
            .extend(vec![
                json!({"type":"reasoning.encrypted","index":1,"data":"que"}),
            ])
            .unwrap();
        let continuation = details.into_continuation("vendor/model").unwrap();
        assert_eq!(
            stored(&continuation, "vendor/model").unwrap(),
            &json!([
                {"type":"reasoning.text","index":0,"text":"Let me think.","signature":"sig","format":"anthropic-claude-v1"},
                {"type":"reasoning.encrypted","index":1,"data":"opaque","id":"r1"}
            ])
        );
        // Another model must not receive these blocks.
        assert!(stored(&continuation, "vendor/other").is_none());
        assert!(Details::default().into_continuation("m").is_none());
    }
}
