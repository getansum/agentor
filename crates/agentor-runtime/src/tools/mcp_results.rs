//! Session-owned MCP outputs. Only compact references enter portable history.
use crate::media::MediaStore;
use base64::{Engine, engine::general_purpose::STANDARD};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    io,
    sync::{Arc, Mutex},
};

const DEFAULT_PAGE: usize = 16 * 1024;

#[cfg(test)]
mod tests {
    use super::*;
    use agentor_model::ModelRequest;
    #[test]
    fn mcp_pages_preserve_utf8_and_media_stays_out_of_history()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let store = McpResults::new(&dir.path().canonicalize()?);
        let data = json!({"content":[{"type":"text","text":"😀я".repeat(20_000)}],"isError":true});
        let original = data.to_string();
        let summary = store.retain(data)?;
        assert_eq!(summary["isError"], true);
        let mut text = summary["preview"]
            .as_str()
            .ok_or("missing preview")?
            .to_owned();
        while text.len() < original.len() {
            let page = store.read(&serde_json::from_value(
                json!({"id":summary["mcp_result"],"offset":text.len(),"bytes":8191}),
            )?)?;
            text.push_str(page["text"].as_str().ok_or("missing text")?);
        }
        assert_eq!(original, text);
        let desc = store.1.rgba(1, 1, vec![255; 4])?;
        let encoded = STANDARD.encode(store.1.load(&desc)?);
        let image = store
            .retain(json!({"content":[{"type":"image","mimeType":"image/png","data":encoded}]}))?;
        let mut request = ModelRequest {
            model: "test".into(),
            instructions: None,
            tools: vec![],
            generation: Default::default(),
            images: Default::default(),
            messages: vec![agentor_model::Message::Tool(agentor_model::ToolResult {
                images: serde_json::from_value(image["agentor_images"].clone())?,
                tool_call_id: "c".into(),
                content: image.to_string(),
            })],
        };
        let restored = McpResults::new(&dir.path().canonicalize()?);
        restored.1.attach(&mut request)?;
        assert_eq!(
            request.images[&0][0],
            format!("data:image/png;base64,{encoded}")
        );
        assert!(!serde_json::to_string(&request)?.contains(&encoded));
        Ok(())
    }
}
#[derive(Clone)]
pub(crate) struct McpResults(Arc<Mutex<BTreeMap<String, String>>>, MediaStore);

impl McpResults {
    pub(super) fn new(root: &std::path::Path) -> Self {
        Self(Default::default(), MediaStore::new(root))
    }
    pub(super) fn retain(&self, mut data: Value) -> io::Result<Value> {
        // A remote server cannot supply a local attachment reference.
        if let Some(object) = data.as_object_mut() {
            object.remove("agentor_images");
        }
        let raw = data.to_string();
        let mut images = Vec::new();
        let payload = if data["status"] == "completed" && data["result"].is_object() {
            &mut data["result"]
        } else {
            &mut data
        };
        for block in payload
            .get_mut("content")
            .and_then(Value::as_array_mut)
            .into_iter()
            .flatten()
        {
            image(block, &mut images);
        }
        for block in payload
            .get_mut("contents")
            .and_then(Value::as_array_mut)
            .into_iter()
            .flatten()
        {
            image(block, &mut images);
        }
        for message in payload
            .get_mut("messages")
            .and_then(Value::as_array_mut)
            .into_iter()
            .flatten()
        {
            if let Some(block) = message.get_mut("content") {
                image(block, &mut images);
            }
        }
        if raw.len() <= DEFAULT_PAGE && images.is_empty() {
            return Ok(data);
        }
        let id = blake3::hash(raw.as_bytes()).to_hex().to_string();
        let mut result = json!({"mcp_result":id,"bytes":raw.len(),"images":images.len(),"read":"Use mcp_result with id and offset for the original JSON. Do not repeat the call."});
        if !images.is_empty() {
            let mut refs = Vec::new();
            for encoded in &images {
                refs.push(
                    self.1
                        .store(&STANDARD.decode(encoded).map_err(io::Error::other)?)?,
                );
            }
            result["agentor_images"] = json!(refs);
        }
        if let Some(error) = data.get("isError") {
            result["isError"] = error.clone();
        }
        let preview = if images.is_empty() {
            None
        } else {
            Some(data.to_string())
        };
        let text = preview.as_deref().unwrap_or(&raw);
        let end = text.floor_char_boundary(DEFAULT_PAGE.min(text.len()));
        result["preview"] = json!(&text[..end]);
        if preview.is_none() {
            result["next_offset"] = json!(end);
        }
        self.0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entry(id)
            .or_insert(raw);
        Ok(result)
    }
    pub(super) fn read(&self, args: &serde_json::Map<String, Value>) -> io::Result<Value> {
        let invalid = || io::Error::other("invalid MCP result id or UTF-8 byte range");
        let id = args.get("id").and_then(Value::as_str).ok_or_else(invalid)?;
        let entries = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let text = entries.get(id).ok_or_else(invalid)?;
        let number = |name, default| {
            args.get(name).map_or(Ok(default), |v| {
                v.as_u64()
                    .and_then(|n| usize::try_from(n).ok())
                    .ok_or_else(invalid)
            })
        };
        let start = number("offset", 0)?;
        let bytes = number("bytes", DEFAULT_PAGE)?;
        if !text.is_char_boundary(start) || bytes == 0 {
            return Err(invalid());
        }
        let end = text.ceil_char_boundary(start.saturating_add(bytes).min(text.len()));
        Ok(json!({"text":&text[start..end],"next_offset":(end<text.len()).then_some(end)}))
    }
}
fn image(block: &mut Value, images: &mut Vec<String>) {
    if block["type"] == "resource" {
        if let Some(resource) = block.get_mut("resource") {
            image(resource, images);
        }
        return;
    }
    let key = if block["type"] == "image" {
        "data"
    } else {
        "blob"
    };
    if let Some("image/png" | "image/jpeg" | "image/webp" | "image/gif") =
        block["mimeType"].as_str()
        && let Some(data) = block[key].as_str()
    {
        images.push(data.to_owned());
        block[key] = json!("[image attached]");
    }
}
