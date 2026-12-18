use std::{error::Error, num::NonZeroU32};

use agentor_memory::MemoryId;
use agentor_tools::builtin::memory::Request;
use serde_json::{Value, json};

use crate::memory::{LocalMemory, MemoryPreview, SaveObservationOutcome};

pub(super) fn invoke(
    memory: &LocalMemory,
    request: Request,
    root: &std::path::Path,
) -> Result<Value, Box<dyn Error>> {
    match request {
        Request::Search(query) => search(memory, &query, root),
        Request::Add(args) => {
            let outcome = memory.save_observation(
                root,
                MemoryId::new(args.id)?,
                args.text,
                args.source,
                args.reference,
                args.replace_revision.as_deref(),
            )?;
            let status = match outcome {
                SaveObservationOutcome::Saved => "saved",
                SaveObservationOutcome::Updated => "updated",
                SaveObservationOutcome::NotFound => "not_found",
                SaveObservationOutcome::Conflict => "conflict",
            };
            Ok(json!({"status":status,"scope":memory.scope_kind(),"storage":"sqlite"}))
        }
    }
}

fn search(
    memory: &LocalMemory,
    query: &str,
    root: &std::path::Path,
) -> Result<Value, Box<dyn Error>> {
    let limit = const { NonZeroU32::new(20).unwrap() };
    let entries = memory.search(query, limit)?;
    let mut remaining = 16 * 1024;
    let mut budget = 4 * 1024 * 1024;
    let mut output = Vec::new();
    let mut truncated = entries.len() == limit.get() as usize;
    for entry in entries {
        let preview = MemoryPreview::new(entry);
        let mut item = memory.context_data(root, &preview, &mut budget);
        item["revision"] = json!(preview.revision());
        let length = item.to_string().len();
        if length > remaining {
            truncated = true;
            break;
        }
        remaining -= length;
        output.push(item);
    }
    Ok(
        json!({"entries":output,"truncated":truncated,"scope":memory.scope_kind(),"storage":"sqlite"}),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use agentor_memory::{MemoryScope, ScopeId};

    #[test]
    fn search_after_reopen_flags_changed_source_but_preserves_user_decision()
    -> Result<(), Box<dyn Error>> {
        let directory = tempfile::tempdir()?;
        let root = directory.path().canonicalize()?;
        let db = root.join("memory.sqlite3");
        let scope = MemoryScope::Project(ScopeId::new("fixture")?);
        let source = root.join("source.rs");
        std::fs::write(&source, "fn original() {}")?;
        let store = LocalMemory::open(&db, scope.clone())?;
        store.add(
            MemoryId::new("decision")?,
            "keep the source decision".into(),
        )?;
        let request = Request::parse(
            "memory_add",
            json!({"id":"observation","source":"code","text":"source contains original","reference":"source.rs"}),
        )?;
        assert_eq!(invoke(&store, request, &root)?["status"], "saved");
        drop(store);
        let store = LocalMemory::open(&db, scope)?;
        let search = || invoke(&store, Request::Search("source".into()), &root);
        assert!(
            search()?["entries"]
                .as_array()
                .unwrap()
                .iter()
                .any(|note| note["id"] == "observation" && note["needs_verification"] == false)
        );
        std::fs::write(&source, "fn changed() {}")?;
        let results = search()?;
        let entries = results["entries"].as_array().unwrap();
        assert!(
            entries
                .iter()
                .any(|note| note["id"] == "observation" && note["needs_verification"] == true)
        );
        assert!(entries.iter().any(|note| note["id"] == "decision"
            && note["source"] == "user"
            && note["needs_verification"].is_null()));
        Ok(())
    }
}
