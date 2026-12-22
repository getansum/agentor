//! Session-owned MCP outputs. Only compact references enter portable history.
use crate::media::MediaStore;
use base64::{Engine, engine::general_purpose::STANDARD};
use serde_json::{Value, json};
use std::{
    fs::File,
    io::{self, Read, Seek, SeekFrom, Write},
    sync::{Arc, Mutex},
};

const DEFAULT_PAGE: usize = 16 * 1024;

#[cfg(test)]
mod tests {
    use super::*;
    use agentor_model::ModelRequest;

    #[test]
    fn archive_is_session_scoped_and_deduplicated() -> io::Result<()> {
        let workspace = tempfile::tempdir()?;
        let store = McpResults::new(workspace.path());
        assert_eq!(
            store.retain(json!({"small": true}))?,
            json!({"small": true})
        );
        assert!(store.0.lock().unwrap().is_none());
        let value = json!({"text": "😀".repeat(DEFAULT_PAGE)});
        let id = store.retain(value.clone())?["mcp_result"].clone();
        assert_eq!(store.retain(value)?["mcp_result"], id);
        let path = store.0.lock().unwrap().as_ref().unwrap().path().to_owned();
        assert_eq!(path.read_dir()?.count(), 1);
        let args = |offset, bytes| {
            json!({"id": id, "offset": offset, "bytes": bytes})
                .as_object()
                .unwrap()
                .clone()
        };
        let reader = store.clone();
        drop(store);
        assert_eq!(reader.read(&args(9, 1))?["text"], "😀");
        assert_eq!(
            reader.read(&args(10, 1)).unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );
        assert_eq!(
            McpResults::new(workspace.path())
                .read(&args(0, 1))
                .unwrap_err()
                .kind(),
            io::ErrorKind::NotFound
        );
        assert_eq!(
            reader
                .read(json!({"id":"../outside"}).as_object().unwrap())
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidInput
        );
        drop(reader);
        assert!(!path.exists());
        Ok(())
    }

    #[test]
    fn archive_failure_keeps_preview_without_advertising_a_reader() -> io::Result<()> {
        let workspace = tempfile::tempdir()?;
        let store = McpResults::new(workspace.path());
        let archive = tempfile::tempdir()?;
        std::fs::remove_dir(archive.path())?;
        *store.0.lock().unwrap() = Some(archive);
        let summary = store.retain(json!({"isError": true, "text": "x".repeat(DEFAULT_PAGE)}))?;
        assert_eq!(summary["archive_unavailable"], true);
        assert_eq!(summary["isError"], true);
        assert!(summary.get("mcp_result").is_none());
        assert!(summary.get("next_offset").is_none());
        assert!(summary["preview"].as_str().unwrap().contains("text"));
        Ok(())
    }
    #[test]
    fn oversized_mcp_page_requests_are_clamped() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let store = McpResults::new(&dir.path().canonicalize()?);
        let value = json!({"text": "😀".repeat(DEFAULT_PAGE)});
        let original = value.to_string();
        let summary = store.retain(value)?;
        let mut offset = 0;
        let mut restored = String::new();
        loop {
            let page = store.read(&serde_json::from_value(
                json!({"id":summary["mcp_result"],"offset":offset,"bytes":usize::MAX}),
            )?)?;
            let text = page["text"].as_str().ok_or("missing text")?;
            assert!(!text.is_empty() && text.len() <= DEFAULT_PAGE);
            restored.push_str(text);
            let Some(next) = page["next_offset"].as_u64() else {
                break;
            };
            offset += text.len();
            assert_eq!(next, offset as u64);
        }
        assert_eq!(restored, original);
        Ok(())
    }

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
            continuations: Vec::new(),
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
pub(crate) struct McpResults(Arc<Mutex<Option<tempfile::TempDir>>>, MediaStore);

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
        match self.archive(&id, raw.as_bytes()) {
            Ok(()) if preview.is_none() => result["next_offset"] = json!(end),
            Ok(()) => {}
            Err(error) => {
                // The external call already ran. Keep its preview and status,
                // but do not advertise a reader for an incomplete archive.
                agentor_diagnostics::warn!(event = "mcp_result_archive_failed", kind = ?error.kind());
                if let Some(object) = result.as_object_mut() {
                    object.remove("mcp_result");
                }
                result["archive_unavailable"] = json!(true);
                result["read"] = json!(
                    "Original MCP result could not be archived. Use the preview. Do not repeat the call just to recover output."
                );
            }
        }
        Ok(result)
    }

    fn archive(&self, id: &str, raw: &[u8]) -> io::Result<()> {
        let mut state = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if state.is_none() {
            let mut builder = tempfile::Builder::new();
            builder.prefix("agentor-mcp-");
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                builder.permissions(std::fs::Permissions::from_mode(0o700));
            }
            *state = Some(builder.tempdir()?);
        }
        let directory = state
            .as_ref()
            .ok_or_else(|| io::Error::other("MCP archive unavailable"))?;
        let path = directory.path().join(id);
        if path.try_exists()? {
            return Ok(());
        }
        let mut file = tempfile::NamedTempFile::new_in(directory.path())?;
        file.write_all(raw)?;
        // Publish only complete responses. Holding the lock also deduplicates concurrent writes.
        file.persist_noclobber(path)?;
        Ok(())
    }
    pub(super) fn read(&self, args: &serde_json::Map<String, Value>) -> io::Result<Value> {
        let invalid = || {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid MCP result id or UTF-8 byte range",
            )
        };
        let unavailable = || {
            io::Error::new(
                io::ErrorKind::NotFound,
                "MCP result is not available in this session; do not repeat the external call just to recover its output",
            )
        };
        // IDs are generated locally and are never interpreted as arbitrary paths.
        let id = args
            .get("id")
            .and_then(Value::as_str)
            .filter(|id| {
                id.len() == 64
                    && id
                        .bytes()
                        .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
            })
            .ok_or_else(invalid)?;
        let mut file = {
            let archive = self.0.lock().unwrap_or_else(|e| e.into_inner());
            let dir = archive.as_ref().ok_or_else(unavailable)?;
            File::open(dir.path().join(id)).map_err(|_| unavailable())?
        };
        let len = file.metadata().map_err(|_| unavailable())?.len();
        let number = |name, default| {
            args.get(name).map_or(Ok(default), |v| {
                v.as_u64()
                    .and_then(|n| usize::try_from(n).ok())
                    .ok_or_else(invalid)
            })
        };
        let start = number("offset", 0)?;
        let bytes = number("bytes", DEFAULT_PAGE)?.min(DEFAULT_PAGE);
        let offset = start as u64;
        if offset > len || bytes == 0 {
            return Err(invalid());
        }
        file.seek(SeekFrom::Start(offset))
            .map_err(|_| unavailable())?;
        let size = (len - offset).min(bytes.max(4) as u64) as usize;
        let mut buffer = vec![0; size];
        file.read_exact(&mut buffer).map_err(|_| unavailable())?;
        let text = match std::str::from_utf8(&buffer) {
            Ok(text) => text,
            Err(error) if error.error_len().is_none() && offset + (size as u64) < len => {
                std::str::from_utf8(&buffer[..error.valid_up_to()]).map_err(|_| invalid())?
            }
            Err(_) => return Err(invalid()),
        };
        let mut end = text.floor_char_boundary(bytes.min(text.len()));
        if end == 0 && !text.is_empty() {
            // A request shorter than one code point still advances.
            end = text.ceil_char_boundary(1);
        }
        let next = offset + end as u64;
        Ok(json!({"text":&text[..end],"next_offset":(next<len).then_some(next)}))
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
