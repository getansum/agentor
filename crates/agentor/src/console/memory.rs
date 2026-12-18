use std::{
    io::{self, Write},
    num::NonZeroU32,
};

#[cfg(test)]
use agentor_runtime::memory::MemoryError;
use agentor_runtime::memory::{LocalMemory, LocalMemoryError};
use agentor_runtime::memory::{MemoryDeleteOutcome, MemoryEntry, MemoryId, MemoryUpdateOutcome};
use agentor_tui::{PromptInput, TerminalEvent, TerminalRenderer};

#[cfg(test)]
use crate::cli::MemoryOptions;

use super::confirm;

#[cfg(test)]
#[path = "memory_tests.rs"]
mod tests;

const RESULT_LIMIT: NonZeroU32 = NonZeroU32::new(20).unwrap();
const DISABLED: &str =
    "Memory is disabled. Start Agentor with --memory-db PATH --memory-scope user|project:ID.";
const NOT_FOUND: &str = "Memory entry not found in the selected scope.";

/// Local memory for console commands, limited to one explicitly selected scope.
pub(crate) struct MemoryView(pub(crate) LocalMemory);

#[cfg(test)]
impl MemoryView {
    pub(crate) fn open(options: MemoryOptions) -> Result<Self, MemoryError> {
        LocalMemory::open(options.database, options.scope).map(Self)
    }
}

pub(super) fn automatic(
    argument: &str,
    memory: Option<&MemoryView>,
    output: &mut impl Write,
) -> io::Result<()> {
    let mut renderer = TerminalRenderer::new(output);
    let Some(memory) = memory else {
        return renderer.render(TerminalEvent::Error(DISABLED));
    };
    let status = match argument {
        "" => memory.0.automatic_enabled(),
        "off" | "on" => {
            let enabled = argument == "on";
            memory.0.set_automatic_enabled(enabled).map(|()| enabled)
        }
        _ => return renderer.render(TerminalEvent::Error("Usage: /memory-auto [on|off]")),
    };
    match status {
        Ok(true) => renderer.render(TerminalEvent::Result("Automatic memory capture is on.")),
        Ok(false) => renderer.render(TerminalEvent::Result("Automatic memory capture is off.")),
        Err(error) => renderer.render(TerminalEvent::Error(&error.to_string())),
    }
}

pub(super) fn show(
    query: &str,
    memory: Option<&MemoryView>,
    output: &mut impl Write,
) -> io::Result<()> {
    let mut renderer = TerminalRenderer::new(output);
    let Some(memory) = memory else {
        return renderer.render(TerminalEvent::Error(DISABLED));
    };
    let entries = match memory.0.search(query, RESULT_LIMIT) {
        Ok(entries) => entries,
        Err(error) => return renderer.render(TerminalEvent::Error(&error.to_string())),
    };
    if entries.is_empty() {
        return renderer.render(TerminalEvent::Result("No matching memory entries."));
    }
    for entry in &entries {
        renderer.render(TerminalEvent::Result(&format!(
            "{}: {}",
            entry.id.as_str(),
            entry.text
        )))?;
    }
    if entries.len() == RESULT_LIMIT.get() as usize {
        renderer.render(TerminalEvent::Result(&format!(
            "Showing up to {RESULT_LIMIT} entries. Use /memory <search text> to narrow the results."
        )))?;
    }
    Ok(())
}

/// Manually replaces one existing entry in the explicitly configured local scope.
/// Shows the current entry and proposed text, then reads a separate confirmation
/// line from the console input. Only `yes` followed by LF or CRLF authorizes a
/// write; every other response (including EOF) cancels the edit.
///
/// No transaction stays open during confirmation. If the displayed entry has
/// changed or disappeared, reports the outcome without retrying. The replacement
/// is recorded as a new user statement without a source reference. Reports storage
/// errors in the console and propagates terminal I/O errors. An output error after
/// a successful update does not roll back the edit.
fn edit(
    id: &MemoryId,
    text: &str,
    memory: Option<&mut MemoryView>,
    input: &mut impl PromptInput,
    output: &mut impl Write,
) -> io::Result<()> {
    let mut renderer = TerminalRenderer::new(&mut *output);
    let Some(memory) = memory else {
        return renderer.render(TerminalEvent::Error(DISABLED));
    };
    let entry = match memory.0.preview(id) {
        Ok(Some(entry)) => entry,
        Ok(None) => return renderer.render(TerminalEvent::Error(NOT_FOUND)),
        Err(error) => return renderer.render(TerminalEvent::Error(&error.to_string())),
    };
    display_entry(&mut renderer, entry.entry())?;
    renderer.render(TerminalEvent::Result(&format!("New text: {text:?}")))?;
    if !confirm(
        input,
        output,
        "Type yes and press Enter to update this memory entry. Any other response cancels.",
    )? {
        return TerminalRenderer::new(output)
            .render(TerminalEvent::Result("Memory edit cancelled."));
    }
    let mut renderer = TerminalRenderer::new(output);

    match memory.0.edit(&entry, text) {
        Ok(MemoryUpdateOutcome::Updated) => {
            renderer.render(TerminalEvent::Result("Memory updated."))
        }
        Ok(MemoryUpdateOutcome::NotFound) => renderer.render(TerminalEvent::Error(NOT_FOUND)),
        Ok(MemoryUpdateOutcome::Conflict) => renderer.render(TerminalEvent::Error(
            "Memory entry changed since it was displayed. Review it before editing again.",
        )),
        Err(LocalMemoryError::Clock) => renderer.render(TerminalEvent::Error(
            "Could not record the time of the memory edit.",
        )),
        Err(error) => renderer.render(TerminalEvent::Error(&error.to_string())),
    }
}

pub(super) fn edit_command(
    argument: &str,
    memory: Option<&mut MemoryView>,
    input: &mut impl PromptInput,
    output: &mut impl Write,
) -> io::Result<()> {
    let (id, text) = match parse_entry_argument(
        argument,
        "Usage: /memory-edit <id> <new text> or /memory-edit [\"id\", \"new text\"]",
    ) {
        Ok(entry) => entry,
        Err(error) => return TerminalRenderer::new(output).render(TerminalEvent::Error(&error)),
    };
    edit(&id, &text, memory, input, output)
}

pub(super) fn delete_command(
    argument: &str,
    memory: Option<&mut MemoryView>,
    input: &mut impl PromptInput,
    output: &mut impl Write,
) -> io::Result<()> {
    let mut renderer = TerminalRenderer::new(&mut *output);
    let Some(memory) = memory else {
        return renderer.render(TerminalEvent::Error(DISABLED));
    };
    let argument = argument.trim_start();
    let id = if argument.starts_with('"') {
        serde_json::from_str::<String>(argument).ok()
    } else {
        Some(argument.to_owned())
    };
    let Some(id) = id.and_then(|id| MemoryId::new(id).ok()) else {
        return renderer.render(TerminalEvent::Error("Usage: /memory-delete <id>"));
    };
    let entry = match memory.0.preview(&id) {
        Ok(Some(entry)) => entry,
        Ok(None) => return renderer.render(TerminalEvent::Error(NOT_FOUND)),
        Err(error) => return renderer.render(TerminalEvent::Error(&error.to_string())),
    };
    display_entry(&mut renderer, entry.entry())?;
    if !confirm(
        input,
        output,
        "Type yes and press Enter to delete this memory entry. Any other response cancels.",
    )? {
        return TerminalRenderer::new(output)
            .render(TerminalEvent::Result("Memory deletion cancelled."));
    }
    let mut renderer = TerminalRenderer::new(output);
    match memory.0.delete(&entry) {
        Ok(MemoryDeleteOutcome::Deleted) => {
            renderer.render(TerminalEvent::Result("Memory deleted."))
        }
        Ok(MemoryDeleteOutcome::NotFound) => renderer.render(TerminalEvent::Error(NOT_FOUND)),
        Ok(MemoryDeleteOutcome::Conflict) => renderer.render(TerminalEvent::Error(
            "Memory entry changed since it was displayed. Review it before deleting again.",
        )),
        Err(error) => renderer.render(TerminalEvent::Error(&error.to_string())),
    }
}

pub(super) fn consolidate_command(
    argument: &str,
    memory: Option<&MemoryView>,
    input: &mut impl PromptInput,
    output: &mut impl Write,
) -> io::Result<()> {
    let mut renderer = TerminalRenderer::new(&mut *output);
    let Some(memory) = memory else {
        return renderer.render(TerminalEvent::Error(DISABLED));
    };
    let Some((retain, retire)) = parse_consolidation_ids(argument) else {
        return renderer.render(TerminalEvent::Error(
            "Usage: /memory-consolidate <keep-id> <retire-id> or /memory-consolidate [\"keep-id\", \"retire-id\"]",
        ));
    };
    let preview = match memory.0.preview_consolidation(&retain, &retire) {
        Ok(Some(preview)) => preview,
        Ok(None) => {
            return renderer.render(TerminalEvent::Error(
                "Both entries must exist in the selected scope and fit the consolidation preview limits.",
            ));
        }
        Err(error) => return renderer.render(TerminalEvent::Error(&error.to_string())),
    };
    renderer.render(TerminalEvent::Result("Keep this entry:"))?;
    display_entry(&mut renderer, preview.retained())?;
    renderer.render(TerminalEvent::Result("Retire this observation:"))?;
    display_entry(&mut renderer, preview.redundant())?;
    if !confirm(
        input,
        output,
        "Type yes and press Enter to remove the redundant observation. Any other response cancels.",
    )? {
        return TerminalRenderer::new(output)
            .render(TerminalEvent::Result("Memory consolidation cancelled."));
    }
    let mut renderer = TerminalRenderer::new(output);
    match preview.apply() {
        Ok(true) => renderer.render(TerminalEvent::Result("Memory consolidated.")),
        Ok(false) => renderer.render(TerminalEvent::Error(
            "A memory entry changed or was deleted after preview. Review both entries again.",
        )),
        Err(error) => renderer.render(TerminalEvent::Error(&error.to_string())),
    }
}

fn parse_consolidation_ids(argument: &str) -> Option<(MemoryId, MemoryId)> {
    let argument = argument.trim();
    if argument.len() > 8192 {
        return None;
    }
    let (retain, retire) = if argument.starts_with('[') {
        serde_json::from_str::<(String, String)>(argument).ok()?
    } else {
        let mut ids = argument.split_whitespace();
        let pair = (ids.next()?, ids.next()?);
        if ids.next().is_some() {
            return None;
        }
        (pair.0.to_owned(), pair.1.to_owned())
    };
    Some((MemoryId::new(retain).ok()?, MemoryId::new(retire).ok()?))
}

fn display_entry(
    renderer: &mut TerminalRenderer<impl Write>,
    entry: &MemoryEntry,
) -> io::Result<()> {
    renderer.render(TerminalEvent::Result(&format!(
        "Current memory entry {:?}: {:?}",
        entry.id.as_str(),
        entry.text,
    )))?;
    renderer.render(TerminalEvent::Result(&format!(
        "Source: {:?}; reference: {:?}; recorded at: {} Unix ms",
        entry.provenance.source, entry.provenance.reference, entry.provenance.recorded_at_unix_ms,
    )))
}

/// Inserts a user statement into the explicitly selected local scope. An existing
/// ID or identical text in that scope is an error and leaves the entry unchanged.
/// Reports argument and storage errors in the console, and propagates output I/O
/// errors. An output error after a successful insertion does not roll it back.
pub(super) fn add_command(
    argument: &str,
    memory: Option<&MemoryView>,
    output: &mut impl Write,
) -> io::Result<()> {
    let mut renderer = TerminalRenderer::new(output);
    let (id, text) = match parse_entry_argument(
        argument,
        "Usage: /memory-add <id> <text> or /memory-add [\"id\", \"text\"]",
    ) {
        Ok(entry) => entry,
        Err(error) => return renderer.render(TerminalEvent::Error(&error)),
    };
    let Some(memory) = memory else {
        return renderer.render(TerminalEvent::Error(DISABLED));
    };
    match memory.0.add(id, text) {
        Ok(()) => renderer.render(TerminalEvent::Result("Memory added.")),
        Err(LocalMemoryError::Clock) => renderer.render(TerminalEvent::Error(
            "Could not record the time of the memory addition.",
        )),
        Err(error) => renderer.render(TerminalEvent::Error(&error.to_string())),
    }
}

fn parse_entry_argument(argument: &str, usage: &str) -> Result<(MemoryId, String), String> {
    let argument = argument.trim_start();
    let fields = if argument.starts_with('[') {
        serde_json::from_str::<(String, String)>(argument).ok()
    } else {
        argument
            .split_once(char::is_whitespace)
            .map(|(id, text)| (id.to_owned(), text.trim_start().to_owned()))
    };
    let Some((id, text)) = fields.filter(|(_, text)| !text.trim().is_empty()) else {
        return Err(usage.to_owned());
    };
    let id = MemoryId::new(id).map_err(|error| error.to_string())?;
    Ok((id, text))
}
