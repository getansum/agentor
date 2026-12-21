use std::{
    collections::{HashMap, HashSet, VecDeque},
    error::Error,
    fs::File,
    io,
    ops::Range,
    path::{Path, PathBuf},
};

use crate::{
    DirectoryEntryKind, EditFile, MutationError, PlannedEdit, ReadOptions, ReadResult, Replacement,
    StreamEdit, Workspace, mutation::EditFileVersion,
};
use agentor_config::{EditConflictStrategy, EditFormat};
use serde::Deserialize;
use serde_json::{Value, json};

use super::{Editing, Tool, decode, hashline};

mod recovery;
#[cfg(test)]
mod tests;

const MERGE_BYTES: usize = 128 * 1024;
const SNAPSHOT_CACHE_SIZE: usize = 8;
const VIEW_BYTES: usize = 16 * 1024;
const VIEW_LINES: usize = 200;
const BATCH_PAGE_BYTES: usize = 60 * 1024;
const BATCH_FILE_BYTES: usize = 4 * 1024;
const BATCH_PATH_BYTES: usize = 4 * 1024;

pub(super) fn read_definition(can_edit: bool, format: EditFormat) -> Value {
    let mut definition = json!({
        "name":Tool::Read.name(), "description":"Read a UTF-8 file by inclusive 1-based line range. If next_args is present, pass it verbatim to read for the next file or directory page. Use read_batch for several files.", "parameters":{
            "type":"object", "required":["path"], "additionalProperties":false,
            "properties":{"path":{"type":"string"}, "start_line":{"type":"integer","minimum":1}, "end_line":{"type":"integer","minimum":1}, "after":{"type":"string"}, "start_byte":{"type":"integer","minimum":0,"description":"UTF-8 byte offset within start_line; use next_args."}}
        }
    });
    if can_edit {
        let contents = match format {
            EditFormat::Exact => "exact text",
            EditFormat::Hashline => "lines with a label and exact text including any line ending",
        };
        definition["description"] = json!(format!(
            "UTF-8 lines (1-based inclusive) or directory. If next_args is present, pass it verbatim to read. For ordinary edits, read the file first, then call edit with the same path and omit snapshot_id. The response marks an editable page with edit_ready:true. If absent or for a large file, read with for_edit:true and use the returned snapshot_id, never a placeholder. For a recheck use if_unchanged instead of snapshot_id. Max {VIEW_LINES} lines/{VIEW_BYTES} bytes per page. Edits use {contents}."
        ));
        definition["parameters"]["properties"]["for_edit"] = json!({"type":"boolean"});
        definition["parameters"]["properties"]["snapshot_id"] = json!({"type":"string","pattern":"^[0-9a-f]{32}$","description":"Continue a for_edit snapshot."});
        definition["parameters"]["properties"]["if_unchanged"] = json!({"type":"string","pattern":"^[0-9a-f]{32}$","description":"Recheck same for_edit range by snapshot ID: unchanged:true or fresh page. Not for continuation."});
    }
    definition
}

pub(super) fn read_batch_definition() -> Value {
    json!({
        "name":Tool::ReadBatch.name(),
        "description":"Read UTF-8 files in order, same 1-based inclusive range. Continue the batch at next_offset using the same paths and range. Use result.next_args with read for one file. partial:true indicates per-path errors; successful rows remain usable.",
        "parameters":{
            "type":"object", "required":["paths"], "additionalProperties":false,
            "properties":{
                "paths":{"type":"array", "minItems":1, "maxItems": Workspace::MAX_READ_BATCH_SIZE,
                    "items":{"type":"string","maxLength":BATCH_PATH_BYTES}},
                "offset":{"type":"integer","minimum":0},
                "start_line":{"type":"integer", "minimum":1},
                "end_line":{"type":"integer", "minimum":1}
            }
        }
    })
}

pub(super) fn mutation_definitions(format: EditFormat) -> [Value; 3] {
    let exact_change = json!({"type":"object","required":["old","new"],"additionalProperties":false,
        "properties":{"old":{"type":"string","minLength":1},"new":{"type":"string"},"at_line":{"type":"integer","minimum":1,"description":"Require exactly one literal old starting on this 1-based snapshot line. No fallback."}}});
    let (description, change_schema) = match format {
        EditFormat::Exact => (
            "Apply exact, non-overlapping replacements. Each old must be unique in the file (or on at_line) and fully visible. Use edit_ready:true ranges of the same path and version this turn, or an explicit snapshot_id from read with for_edit:true.",
            exact_change.clone(),
        ),
        EditFormat::Hashline => hashline::definition(),
    };
    [
        json!({
            "name":Tool::Write.name(), "description":"Create a UTF-8 file and missing parent directories, or replace a file with a snapshot_id from a complete read with for_edit:true. Without snapshot_id an existing target is rejected.", "parameters":{
                "type":"object", "required":["path","text"], "additionalProperties":false,
                "properties":{"path":{"type":"string"}, "text":{"type":"string"}, "snapshot_id":{"type":"string","pattern":"^[0-9a-f]{32}$"}}
            }
        }),
        json!({
            "name":Tool::Edit.name(), "description": description, "parameters":{
                "type":"object", "required":["path","changes"], "additionalProperties":false,
                "properties":{"path":{"type":"string"}, "snapshot_id":{"type":"string","pattern":"^[0-9a-f]{32}$"},
                    "changes":{"type":"array","minItems":1,"items":change_schema}}
            }
        }),
        json!({"name":Tool::ApplyPatch.name(), "description":"Apply exact replacements to multiple existing UTF-8 files. Obtain a read-for-edit snapshot for every file. All files are checked before writing. A publication failure reports which paths were written.", "parameters":{
            "type":"object","required":["files"],"additionalProperties":false,
            "properties":{"files":{"type":"array","minItems":1,"items":{
                "type":"object","required":["path","snapshot_id","changes"],"additionalProperties":false,
                "properties":{"path":{"type":"string"},"snapshot_id":{"type":"string","pattern":"^[0-9a-f]{32}$"},
                    "changes":{"type":"array","minItems":1,"items":exact_change}}
            }}}
        }}),
    ]
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReadArgs {
    path: String,
    start_line: Option<usize>,
    end_line: Option<usize>,
    start_byte: Option<u64>,
    after: Option<String>,
    snapshot_id: Option<String>,
    if_unchanged: Option<String>,
    #[serde(default)]
    for_edit: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReadBatchArgs {
    paths: Vec<String>,
    #[serde(default)]
    offset: usize,
    start_line: Option<usize>,
    end_line: Option<usize>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WriteArgs {
    path: String,
    text: String,
    snapshot_id: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PathArgs {
    path: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DeleteArgs {
    path: String,
    snapshot_id: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct MoveArgs {
    path: String,
    snapshot_id: String,
    destination: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EditArgs {
    path: String,
    snapshot_id: Option<String>,
    changes: Vec<Value>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Change {
    old: String,
    new: String,
    // Only omission permits unanchored matching. Even explicit null must fail.
    #[serde(default, deserialize_with = "line_anchor")]
    at_line: Option<std::num::NonZeroUsize>,
}

fn line_anchor<'de, D: serde::Deserializer<'de>>(
    input: D,
) -> Result<Option<std::num::NonZeroUsize>, D::Error> {
    std::num::NonZeroUsize::deserialize(input).map(Some)
}

impl Change {
    fn located(&self) -> (Replacement<'_>, Option<usize>) {
        (
            Replacement {
                old: &self.old,
                new: &self.new,
            },
            self.at_line.map(Into::into),
        )
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PatchArgs {
    files: Vec<PatchFile>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PatchFile {
    path: String,
    snapshot_id: String,
    changes: Vec<Change>,
}

struct Snapshot {
    id: String,
    path: String,
    file: EditFile,
    shown: Range<u64>,
}

/// Keep the full base only while it is hot. Checked batches can reconstruct an
/// evicted base only if the complete live version still matches this receipt.
struct SnapshotReceipt {
    path: String,
    version: EditFileVersion,
    shown: Range<u64>,
}

#[derive(Default)]
pub(super) struct Snapshots(
    VecDeque<Snapshot>,
    HashMap<String, SnapshotReceipt>,
    VecDeque<ImplicitSnapshot>,
);

struct ImplicitSnapshot {
    path: String,
    file: EditFile,
    shown: Vec<Range<u64>>,
    pending: Vec<Range<u64>>,
}

impl ImplicitSnapshot {
    fn expose(&mut self) {
        self.shown.append(&mut self.pending);
        self.shown.sort_unstable_by_key(|range| range.start);
        self.shown.dedup_by(|right, left| {
            if right.start <= left.end {
                left.end = left.end.max(right.end);
                true
            } else {
                false
            }
        });
    }
}

/// A confirmed filesystem operation and the versions available for history recording.
pub struct FileMutation {
    pub path: PathBuf,
    pub versions: Versions,
    requested_path: String,
}

pub enum Versions {
    Created(String),
    Edited {
        before: String,
        after: String,
    },
    Streamed(File, File),
    Deleted(File),
    Moved {
        destination: PathBuf,
        requested_destination: String,
        version: File,
    },
    Unchanged,
}

impl FileMutation {
    pub fn into_output(self) -> Value {
        let status = match self.versions {
            Versions::Created(_) => "created",
            Versions::Deleted(_) => "deleted",
            Versions::Moved {
                requested_destination,
                ..
            } => {
                return json!({"status":"moved","path":self.requested_path,"destination":requested_destination});
            }
            _ => "edited",
        };
        json!({"status":status, "path":self.requested_path})
    }
}

impl Snapshots {
    pub(super) fn deletion_target(
        &self,
        workspace: &Workspace,
        args: &serde_json::Map<String, Value>,
    ) -> Result<PathBuf, Box<dyn Error>> {
        let args: DeleteArgs = decode(Value::Object(args.clone()))?;
        let index = self.snapshot_index(&args.path, &args.snapshot_id)?;
        Ok(workspace.preflight_patch_target(Path::new(&args.path), &self.0[index].file)?)
    }

    pub(super) fn read(
        &mut self,
        workspace: &Workspace,
        mut args: Value,
        can_edit: bool,
        format: EditFormat,
    ) -> Result<Value, Box<dyn Error>> {
        let mut adjustments = Vec::new();
        if let Some(fields) = args.as_object_mut() {
            let for_edit = fields.get("for_edit");
            let editing = for_edit == Some(&Value::Bool(true));
            let ordinary = for_edit.is_none_or(|value| value == &Value::Bool(false));
            if ordinary && fields.get("start_byte") == Some(&json!(0)) {
                fields.remove("start_byte");
                adjustments.push("Ignored zero byte offset for an ordinary read.");
            }
            const EMPTY_SNAPSHOT: &str = "00000000000000000000000000000000";
            let is_placeholder =
                |field| fields.get(field).and_then(Value::as_str) == Some(EMPTY_SNAPSHOT);
            let snapshot_placeholder = is_placeholder("snapshot_id");
            let recheck_placeholder = is_placeholder("if_unchanged");
            if ((editing && (snapshot_placeholder || recheck_placeholder))
                || (ordinary && snapshot_placeholder && recheck_placeholder))
                && !self.0.iter().any(|snapshot| snapshot.id == EMPTY_SNAPSHOT)
                && !self.1.contains_key(EMPTY_SNAPSHOT)
            {
                if snapshot_placeholder {
                    fields.remove("snapshot_id");
                }
                if recheck_placeholder {
                    fields.remove("if_unchanged");
                }
                adjustments.push("Ignored unissued zero snapshot placeholders.");
            }
        }
        if !can_edit
            && (args
                .get("for_edit")
                .is_some_and(|value| value != &Value::Bool(false))
                || args
                    .get("snapshot_id")
                    .is_some_and(|value| !value.is_null()))
        {
            agentor_diagnostics::warn!(
                event = "read_rejected",
                reason = "edit_permission_required"
            );
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "read for edit is unavailable without project write permission",
            )
            .into());
        }
        let mut args: ReadArgs = decode(args)?;
        agentor_diagnostics::info!(
            event = "read_requested",
            path = args.path,
            for_edit = args.for_edit,
            start_line = args.start_line,
            end_line = args.end_line
        );
        if !args.for_edit
            && args.snapshot_id.is_none()
            && args.if_unchanged.is_none()
            && args.start_byte.unwrap_or(0) == 0
            && normalize_line_range(&mut args.start_line, &mut args.end_line)
        {
            adjustments.push("Swapped reversed line bounds. If end_line was intended as a count, request the intended range explicitly.");
        }
        if args.for_edit {
            if args.after.as_deref() == Some("") {
                args.after = None;
                adjustments.push("Ignored empty directory cursor for a file edit read.");
            }
            if args.snapshot_id.is_some()
                && args.snapshot_id == args.if_unchanged
                && args.start_line.unwrap_or(1) == 1
                && args.start_byte.unwrap_or(0) == 0
            {
                args.snapshot_id = None;
                adjustments
                    .push("Treated matching snapshot_id and if_unchanged as a first-page recheck.");
            }
            if args.after.is_some() {
                return Err(invalid_read_options().into());
            }
            if args.if_unchanged.is_some() && args.snapshot_id.is_some() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "use snapshot_id alone with the returned cursor to continue, \
                     or if_unchanged alone with the original range to recheck; omit both for a fresh snapshot",
                )
                .into());
            }
            let path = args.path.clone();
            let mut output = self
                .capture(workspace, args, format)
                .map_err(|error| recovery::missing(workspace, &path, error))?;
            if !adjustments.is_empty() {
                output["argument_adjustments"] = json!(adjustments);
            }
            return Ok(output);
        }
        if args.snapshot_id.is_some()
            || args.if_unchanged.is_some()
            || (args.start_byte.is_some() && args.start_line.is_none())
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "start_byte requires start_line; snapshot_id and if_unchanged require for_edit: true",
            )
            .into());
        }
        let mut output = if let Some(directory) = read_directory(workspace, &args)
            .map_err(|error| recovery::missing(workspace, &args.path, error.into()))?
        {
            directory
        } else if let Some(page) = (can_edit && args.start_byte.is_none())
            .then(|| self.prepare_edit(workspace, &args, format))
            .transpose()?
            .flatten()
        {
            page
        } else {
            read_lines(workspace, &args)?
        };
        if let Some(after) = output["next_after"].as_str() {
            output["next_args"] = json!({"path":args.path,"after":after});
        } else if output.get("next_args").is_none()
            && let Some(line) = output["next_line"].as_u64()
            && args.end_line.is_none_or(|end| line <= end as u64)
        {
            let mut next = json!({"path":args.path,"start_line":line});
            if let Some(end) = args.end_line {
                next["end_line"] = json!(end);
            }
            output["next_args"] = next;
        }
        if args.after.is_some() && output.get("entries").is_none() {
            adjustments.push("Ignored empty directory cursor for a file.");
        }
        if !adjustments.is_empty() {
            let existing = output
                .as_object_mut()
                .and_then(|object| {
                    object
                        .entry("argument_adjustments")
                        .or_insert(json!([]))
                        .as_array_mut()
                })
                .ok_or_else(|| io::Error::other("invalid read argument adjustments"))?;
            existing.extend(adjustments.into_iter().map(Value::from));
        }
        Ok(output)
    }

    fn prepare_edit(
        &mut self,
        workspace: &Workspace,
        args: &ReadArgs,
        format: EditFormat,
    ) -> io::Result<Option<Value>> {
        // Ordinary inspection must not copy an unbounded file or require a writable target.
        const IMPLICIT_BYTES: u64 = 256 * 1024;
        let mut file =
            match workspace.capture_small_edit_file(Path::new(&args.path), IMPLICIT_BYTES) {
                Ok(Some(file)) => file,
                _ => return Ok(None),
            };
        let start = args.start_line.unwrap_or(1);
        let end = args.end_line.unwrap_or(usize::MAX);
        let page = file.page(start, end, 0, VIEW_LINES, VIEW_BYTES)?;
        if page.shown.is_empty() || page.next_byte.is_some() {
            return Ok(None);
        }
        capture_read(page.lines.iter().map(|line| line.text.as_str()));
        let lines = match format {
            EditFormat::Hashline => hashline::lines(page.lines),
            EditFormat::Exact => page.lines.into_iter().map(|line| {
                let (body, ending) = line.text.strip_suffix("\r\n").map(|body| (body, "\r\n"))
                    .or_else(|| line.text.strip_suffix('\n').map(|body| (body, "\n")))
                    .unwrap_or((&line.text, ""));
                json!({"number":line.label.number(),"text":body,"ending":ending,"truncated":false})
            }).collect(),
        };
        // Only one full version per path. Pending pages cannot authorize an
        // edit until the host exposes the read results to the caller.
        let mut snapshot = self
            .2
            .iter()
            .position(|old| old.path == args.path)
            .and_then(|index| self.2.remove(index))
            .filter(|old| old.file.version() == file.version())
            .unwrap_or_else(|| ImplicitSnapshot {
                path: args.path.clone(),
                file,
                shown: Vec::new(),
                pending: Vec::new(),
            });
        snapshot.pending.push(page.shown);
        if self.2.len() == SNAPSHOT_CACHE_SIZE {
            self.2.pop_front();
        }
        self.2.push_back(snapshot);
        Ok(Some(
            json!({"lines":lines,"next_line":page.next_line,"edit_ready":true}),
        ))
    }

    pub(super) fn expose_reads(&mut self) {
        for snapshot in &mut self.2 {
            snapshot.expose();
        }
    }

    fn capture(
        &mut self,
        workspace: &Workspace,
        args: ReadArgs,
        format: EditFormat,
    ) -> Result<Value, Box<dyn Error>> {
        let ReadArgs {
            path,
            start_line,
            end_line,
            start_byte,
            snapshot_id,
            if_unchanged,
            ..
        } = args;
        let start = start_line.unwrap_or(1);
        let end = end_line.unwrap_or(usize::MAX);
        if start == 0 || end < start {
            agentor_diagnostics::warn!(
                event = "read_rejected",
                reason = "invalid_line_range",
                start,
                end
            );
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "invalid line range").into());
        }
        let (id, page) = if let Some(id) = snapshot_id {
            let index = self.snapshot_index(&path, &id)?;
            let snapshot = &mut self.0[index];
            let page =
                snapshot
                    .file
                    .page(start, end, start_byte.unwrap_or(0), VIEW_LINES, VIEW_BYTES)?;
            if page.shown.start != snapshot.shown.end || page.shown.is_empty() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "continue the snapshot at the next line or byte returned by read",
                )
                .into());
            }
            snapshot.shown.end = page.shown.end;
            (id, page)
        } else {
            let mut file = workspace.capture_edit_file(&path)?;
            let page = file.page(start, end, start_byte.unwrap_or(0), VIEW_LINES, VIEW_BYTES)?;
            // Reuse only after comparing the complete freshly captured version.
            // Never widen the edit range or change an earlier continuation cursor.
            if let Some(index) = self.0.iter().position(|old| {
                old.path == path && old.shown == page.shown && old.file.version() == file.version()
            }) {
                let snapshot = self
                    .0
                    .remove(index)
                    .ok_or_else(|| io::Error::other("missing edit snapshot"))?;
                let id = snapshot.id.clone();
                self.0.push_back(snapshot);
                agentor_diagnostics::debug!(event = "edit_snapshot_reused");
                (id, page)
            } else {
                // The model gets the ID from the result, not from guessing within a tool batch.
                let mut bytes = [0; 16];
                getrandom::fill(&mut bytes).map_err(|error| io::Error::other(error.to_string()))?;
                let id = format!("{:032x}", u128::from_be_bytes(bytes));
                if self.0.len() == SNAPSHOT_CACHE_SIZE
                    && let Some(evicted) = self.0.pop_front()
                {
                    agentor_diagnostics::debug!(
                        event = "edit_snapshot_evicted",
                        path = evicted.path,
                        snapshot_ref = &evicted.id[..12]
                    );
                    self.1.insert(
                        evicted.id,
                        SnapshotReceipt {
                            path: evicted.path,
                            version: evicted.file.version().clone(),
                            shown: evicted.shown,
                        },
                    );
                }
                self.0.push_back(Snapshot {
                    id: id.clone(),
                    path: path.clone(),
                    file,
                    shown: page.shown.clone(),
                });
                (id, page)
            }
        };
        agentor_diagnostics::debug!(
            event = "edit_snapshot_page",
            start,
            end_line,
            lines = page.lines.len(),
            next_line = page.next_line,
            truncated = page.lines.iter().any(|line| line.truncated)
        );

        agentor_diagnostics::debug!(event = "edit_snapshot_issued", snapshot_ref = &id[..12]);
        let mut output = json!({"path":path, "snapshot_id":id});
        if let Some(next_line) = page.next_line {
            output["next_line"] = json!(next_line);
        }
        if let Some(next_byte) = page.next_byte {
            // A long line continues on this page's starting line, regardless of EOF.
            output["next_line"] = json!(start);
            output["next_byte"] = json!(next_byte);
        }
        if let Some(line) = output["next_line"].as_u64()
            && line <= end as u64
        {
            let mut next = json!({"path":path,"for_edit":true,"start_line":line,"snapshot_id":id});
            if let Some(byte) = page.next_byte {
                next["start_byte"] = json!(byte);
            }
            if let Some(end) = end_line {
                next["end_line"] = json!(end);
            }
            output["next_args"] = next;
        }
        if if_unchanged.as_deref() == Some(id.as_str()) {
            output["unchanged"] = json!(true);
            return Ok(output);
        }
        capture_read(page.lines.iter().map(|line| line.text.as_str()));
        match format {
            EditFormat::Exact => {
                if page.lines.iter().any(|line| line.truncated) {
                    output["truncated"] = json!(true);
                }
                let view: String = page.lines.into_iter().map(|line| line.text).collect();
                output["text"] = Value::String(view);
            }
            EditFormat::Hashline => output["lines"] = json!(hashline::lines(page.lines)),
        }
        Ok(output)
    }

    pub(super) fn edit(
        &mut self,
        workspace: &Workspace,
        args: Value,
        editing: Editing,
    ) -> Result<FileMutation, Box<dyn Error>> {
        let args: EditArgs = decode(args)?;
        agentor_diagnostics::info!(event = "edit_requested", path = args.path, replacements = args.changes.len(), format = ?editing.format, conflicts = ?editing.conflicts);
        if args.changes.is_empty() {
            agentor_diagnostics::warn!(event = "edit_rejected", reason = "empty_changes");
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "edit requires at least one change",
            )
            .into());
        }
        let explicit = args.snapshot_id.is_some();
        let (index, base, shown) = if let Some(id) = &args.snapshot_id {
            let index = self.snapshot_index(&args.path, id)?;
            let snapshot = &mut self.0[index];
            (
                index,
                &mut snapshot.file,
                std::slice::from_ref(&snapshot.shown),
            )
        } else {
            let index = self
                .2
                .iter()
                .position(|snapshot| snapshot.path == args.path && !snapshot.shown.is_empty())
                .ok_or_else(snapshot_unavailable)?;
            let snapshot = &mut self.2[index];
            (index, &mut snapshot.file, snapshot.shown.as_slice())
        };
        let path = Path::new(&args.path);
        let merge = explicit && editing.conflicts == EditConflictStrategy::AutoMerge;
        let mut stale = false;
        let result = (|| -> Result<_, Box<dyn Error>> {
            match editing.format {
                EditFormat::Exact => {
                    #[derive(Deserialize)]
                    struct ExactChanges {
                        changes: Vec<Change>,
                    }
                    let ExactChanges { changes } = decode(json!({"changes":args.changes}))?;
                    let result = workspace
                        .plan_located_edit(path, base, changes.iter().map(Change::located), shown)
                        .and_then(|plan| workspace.publish_planned_edit(path, base, plan));
                    stale = matches!(result, Err(MutationError::StaleRead));
                    // Never replay an anchored edit as an unanchored merge.
                    if stale && merge && changes.iter().all(|change| change.at_line.is_none()) {
                        let replacements = changes
                            .iter()
                            .map(|change| change.located().0)
                            .collect::<Vec<_>>();
                        agentor_diagnostics::info!(event = "edit_auto_merge_started");
                        let base = base.load_for_merge(MERGE_BYTES)?;
                        let result = workspace.edit_auto_merge_confirmed(
                            path,
                            &base,
                            &replacements,
                            MERGE_BYTES,
                        )?;
                        return Ok(merged_versions(result));
                    }
                    Ok(streamed_versions(result.map_err(|error| {
                        recovery::replacement(base, shown, error)
                    })?))
                }
                EditFormat::Hashline => {
                    let changes = hashline::decode_changes(args.changes)?;
                    let result = workspace.edit_file_lines_in_ranges(
                        path,
                        base,
                        &hashline::line_edits(&changes),
                        shown,
                    );
                    stale = matches!(result, Err(MutationError::StaleRead));
                    if stale && merge {
                        agentor_diagnostics::info!(event = "edit_auto_merge_started");
                        let base = base.load_for_merge(MERGE_BYTES)?;
                        let replacements = hashline::resolve_changes(base.text(), &changes)?;
                        let result = workspace.edit_hashline_confirmed(
                            path,
                            &base,
                            &replacements,
                            hashline::merge_mode(MERGE_BYTES),
                        )?;
                        return Ok(merged_versions(result));
                    }
                    Ok(streamed_versions(result.map_err(|error| {
                        recovery::replacement(base, shown, error)
                    })?))
                }
            }
        })();
        if stale || result.is_ok() {
            if explicit {
                self.0.remove(index);
            }
            self.2.retain(|snapshot| snapshot.path != args.path);
        }
        let (path, versions) = result?;
        Ok(FileMutation {
            path,
            versions,
            requested_path: args.path,
        })
    }
}

fn streamed_versions(edit: StreamEdit) -> (PathBuf, Versions) {
    let versions = edit
        .versions
        .map_or(Versions::Unchanged, |(before, after)| {
            Versions::Streamed(before, after)
        });
    (edit.path, versions)
}

fn merged_versions(edit: crate::ConfirmedEdit) -> (PathBuf, Versions) {
    let (path, before, after) = edit.into_parts();
    let versions = if before == after {
        Versions::Unchanged
    } else {
        Versions::Edited { before, after }
    };
    (path, versions)
}

fn read_directory(workspace: &Workspace, args: &ReadArgs) -> io::Result<Option<Value>> {
    if let Some(page) = workspace.read_directory(Path::new(&args.path), args.after.as_deref())? {
        if args.start_line.is_some() || args.end_line.is_some() {
            return Err(invalid_read_options());
        }
        let entries = page
            .entries
            .into_iter()
            .map(|(name, kind)| {
                let kind = match kind {
                    DirectoryEntryKind::File => "file",
                    DirectoryEntryKind::Directory => "directory",
                    DirectoryEntryKind::Link => "link",
                    DirectoryEntryKind::Other => "other",
                };
                json!({"name":name,"kind":kind})
            })
            .collect::<Vec<_>>();
        return Ok(Some(
            json!({"entries":entries,"next_after":page.next_after}),
        ));
    }
    if args.after.as_deref().is_some_and(|after| !after.is_empty()) {
        return Err(invalid_read_options());
    }
    Ok(None)
}

fn read_lines(workspace: &Workspace, args: &ReadArgs) -> io::Result<Value> {
    let offset =
        usize::try_from(args.start_byte.unwrap_or_default()).map_err(|_| invalid_read_options())?;
    let result = workspace.read_from(
        Path::new(&args.path),
        ReadOptions {
            start_line: args.start_line,
            end_line: args.end_line,
            limits: crate::OutputLimits {
                max_items: VIEW_LINES,
                max_bytes: VIEW_BYTES,
            },
        },
        offset,
    )?;
    agentor_diagnostics::debug!(
        event = "read_completed",
        lines = result.lines.len(),
        next_line = result.next_line
    );
    Ok(read_output(&args.path, args.end_line, result))
}

fn invalid_read_options() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidInput,
        "line and edit options apply to files; after is only for directories; snapshot_id and if_unchanged cannot be combined. For the first file edit page use path, for_edit:true and optional line range only; omit after, start_byte, snapshot_id and if_unchanged. Use only snapshot IDs returned by read.",
    )
}

fn normalize_line_range(start: &mut Option<usize>, end: &mut Option<usize>) -> bool {
    if matches!((*start, *end), (Some(start), Some(end)) if end > 0 && start > end) {
        std::mem::swap(start, end);
        true
    } else {
        false
    }
}

pub(super) async fn read_batch(workspace: &Workspace, args: Value) -> io::Result<Value> {
    let mut args: ReadBatchArgs = decode(args)?;
    if !(1..=Workspace::MAX_READ_BATCH_SIZE).contains(&args.paths.len()) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "read_batch requires 1 to {} files",
                Workspace::MAX_READ_BATCH_SIZE
            ),
        ));
    }
    if args.offset >= args.paths.len()
        || args.paths.iter().any(|path| path.len() > BATCH_PATH_BYTES)
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "read_batch offset must index paths and each path must be at most 4096 UTF-8 bytes",
        ));
    }
    if args.start_line == Some(0) || args.end_line == Some(0) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid line range",
        ));
    }
    let adjusted = normalize_line_range(&mut args.start_line, &mut args.end_line);
    agentor_diagnostics::info!(
        event = "read_batch_requested",
        file_count = args.paths.len(),
        start_line = args.start_line,
        end_line = args.end_line
    );
    // Coalesce identical spellings only within this call. Later reads must see edits.
    let mut seen = HashSet::new();
    let pending = &args.paths[args.offset..];
    let paths: Vec<_> = pending
        .iter()
        .filter(|path| seen.insert(path.as_str()))
        .collect();
    let options = ReadOptions {
        start_line: args.start_line,
        end_line: args.end_line,
        ..ReadOptions::default()
    };
    let results = workspace.read_batch(&paths, options).await?;
    let mut rows: HashMap<_, _> = paths.into_iter().zip(results).collect();
    let mut values = HashMap::<_, (Value, usize)>::new();
    let mut page = Vec::new();
    let mut remaining = BATCH_PAGE_BYTES;
    for path in pending {
        let (row, size) = if let Some(entry) = values.get(path) {
            entry
        } else {
            let result = rows
                .remove(path)
                .ok_or_else(|| io::Error::other("missing read_batch result"))?;
            let mut row = batch_row(workspace, path, args.end_line, result);
            let mut size = row.to_string().len() + 1;
            if size > BATCH_PAGE_BYTES {
                // The normal per-file limits may exceed the aggregate budget,
                // especially after JSON escaping. Retry just this file with a
                // smaller limit so even a one-row page can advance.
                let mut options = options;
                options.limits.max_bytes = BATCH_FILE_BYTES;
                row = batch_row(
                    workspace,
                    path,
                    args.end_line,
                    workspace.read(path, options),
                );
                size = row.to_string().len() + 1;
            }
            if size > BATCH_PAGE_BYTES {
                return Err(io::Error::other("read_batch row exceeds its page budget"));
            }
            values.entry(path).or_insert((row, size))
        };
        if *size > remaining {
            break;
        }
        remaining -= *size;
        page.push(row.clone());
    }
    let next = args.offset + page.len();
    let failed = page.iter().filter(|row| row.get("error").is_some()).count();
    let mut output = json!({"results":page, "partial":failed > 0,"failed":failed});
    if next < args.paths.len() {
        output["next_offset"] = json!(next);
    }
    if adjusted {
        output["argument_adjustments"] = json!([
            "Swapped reversed line bounds. If end_line was intended as a count, request the intended range explicitly."
        ]);
    }
    Ok(output)
}

fn batch_row(
    workspace: &Workspace,
    path: &str,
    end_line: Option<usize>,
    result: io::Result<ReadResult>,
) -> Value {
    match result {
        Ok(result) => json!({"path":path,"result":read_output(path, end_line, result)}),
        Err(error) => {
            agentor_diagnostics::warn!(event = "read_batch_item_failed", path, kind = ?error.kind(), os_code = error.raw_os_error());
            let error = recovery::missing(workspace, path, error.into());
            let mut row = file_error("read", Some(path), error.as_ref())
                .unwrap_or_else(|| json!({"error":error.to_string()}));
            row["path"] = json!(path);
            row
        }
    }
}

fn capture_read<'a>(lines: impl Iterator<Item = &'a str>) {
    agentor_diagnostics::capture(agentor_diagnostics::ArtifactKind::FileRead, || {
        lines.collect::<String>().into_bytes()
    });
}

fn read_output(path: &str, end_line: Option<usize>, result: ReadResult) -> Value {
    // Ordinary reads strip terminators, unlike edit pages.
    agentor_diagnostics::capture(agentor_diagnostics::ArtifactKind::FileRead, || {
        result
            .lines
            .iter()
            .map(|line| line.text.as_str())
            .collect::<Vec<_>>()
            .join("\n")
            .into_bytes()
    });
    // next_line retains its physical-line meaning. next_args resumes a
    // truncated line even at EOF and never exceeds the requested end.
    let cursor = result
        .lines
        .last()
        .filter(|line| line.truncated)
        .map(|line| (line.number, line.byte_offset + line.text.len()))
        .or_else(|| result.next_line.map(|line| (line, 0)));
    let lines = result
        .lines
        .into_iter()
        .map(|line| {
            let mut item =
                json!({"number":line.number, "text":line.text, "truncated":line.truncated});
            if line.byte_offset != 0 {
                item["byte_offset"] = json!(line.byte_offset);
            }
            item
        })
        .collect::<Vec<_>>();
    let mut output = json!({"lines":lines, "next_line":result.next_line});
    if let Some((line, byte)) = cursor
        && end_line.is_none_or(|end| line <= end)
    {
        let mut next = json!({"path":path,"start_line":line});
        if byte != 0 {
            next["start_byte"] = json!(byte);
        }
        if let Some(end) = end_line {
            next["end_line"] = json!(end);
        }
        output["next_args"] = next;
    }
    output
}

pub(super) fn mkdir(workspace: &Workspace, args: Value) -> Result<Value, Box<dyn Error>> {
    let args: PathArgs = decode(args)?;
    workspace.create_directory(Path::new(&args.path))?;
    Ok(json!({"status":"created","path":args.path}))
}

#[derive(Debug, thiserror::Error)]
#[error("snapshot unavailable for this path; use read with for_edit: true and retry")]
struct SnapshotUnavailable;

fn snapshot_unavailable() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, SnapshotUnavailable)
}

/// Preserve the original diagnostic while providing stable recovery codes for file tools.
pub fn file_error(name: &str, path: Option<&str>, error: &(dyn Error + 'static)) -> Option<Value> {
    if let Some(details) = error.downcast_ref::<recovery::Details>() {
        return details.output(name, path);
    }
    let tool = Tool::from_name(name)?;
    if !matches!(
        tool,
        Tool::Write
            | Tool::Edit
            | Tool::ApplyPatch
            | Tool::Move
            | Tool::Delete
            | Tool::Mkdir
            | Tool::Read
            | Tool::ReadBatch
    ) {
        return None;
    }
    use MutationError::*;
    let reread = "Use read with for_edit:true and retry with the fresh snapshot_id.";
    let (code, hint) = match error.downcast_ref::<MutationError>() {
        Some(StaleRead) => ("stale_read", reread),
        Some(IncompleteRead) => (
            "incomplete_read",
            "Read every page with the same snapshot_id or use edit.",
        ),
        Some(AlreadyExists) if matches!(tool, Tool::Write) => (
            "already_exists",
            "Choose a new path or use read with for_edit:true on the entire file and pass its snapshot_id to write.",
        ),
        Some(AlreadyExists) => ("already_exists", "Choose an unused path."),
        Some(BeforeWriteDenied { .. }) => (
            "before_write_denied",
            "Respect the hook restriction; do not retry this path.",
        ),
        Some(
            EmptyMatch { .. }
            | MatchNotFound { .. }
            | AmbiguousMatch { .. }
            | OverlappingMatch { .. },
        ) => (
            "invalid_replacement",
            "Use unique non-overlapping fragments from the returned page.",
        ),
        other => {
            let io = match other {
                Some(Io(e)) => e,
                _ => error.downcast_ref::<io::Error>()?,
            };
            match io.kind() {
                _ if io.get_ref().is_some_and(|e| e.is::<SnapshotUnavailable>()) => {
                    ("snapshot_unavailable", reread)
                }
                io::ErrorKind::NotFound => (
                    "not_found",
                    "Verify the path and list its parent with read.",
                ),
                io::ErrorKind::NotADirectory => (
                    "not_a_directory",
                    "Choose a path with directory parents only.",
                ),
                io::ErrorKind::PermissionDenied => (
                    "permission_denied",
                    "Choose an authorized path inside the workspace.",
                ),
                io::ErrorKind::InvalidInput => (
                    "invalid_input",
                    "Check the tool arguments and workspace path.",
                ),
                io::ErrorKind::InvalidData => ("invalid_data", "Use UTF-8 text without NUL bytes."),
                _ => ("io_error", "Check the path and filesystem before retrying."),
            }
        }
    };
    let mut data = json!({"error":error.to_string(), "code":code, "hint":hint});
    if let Some(path) = path
        && matches!(
            (tool, code),
            (
                Tool::Write,
                "already_exists" | "snapshot_unavailable" | "stale_read"
            ) | (Tool::Edit, "snapshot_unavailable" | "stale_read")
        )
    {
        data["next_call"] = json!({"name":"read", "arguments":{"path":path, "for_edit":true}});
    }
    Some(data)
}

impl Snapshots {
    fn snapshot_index(&self, path: &str, id: &str) -> io::Result<usize> {
        self.0
            .iter()
            .position(|snapshot| snapshot.id == id && snapshot.path == path)
            .ok_or_else(snapshot_unavailable)
    }

    fn plan_from_snapshot(
        &mut self,
        workspace: &Workspace,
        path: &str,
        id: &str,
        plan: impl FnOnce(&mut EditFile, Range<u64>) -> Result<PlannedEdit, Box<dyn Error>>,
    ) -> Result<(PathBuf, PlannedEdit), Box<dyn Error>> {
        let target = Path::new(path);
        let mut cold_file;
        let (file, shown) = if let Ok(index) = self.snapshot_index(path, id) {
            let snapshot = &mut self.0[index];
            (&mut snapshot.file, snapshot.shown.clone())
        } else if let Some(receipt) = self.1.get(id).filter(|receipt| receipt.path == path) {
            cold_file = workspace.capture_edit_file(target)?;
            if cold_file.version() != &receipt.version {
                return Err(MutationError::StaleRead.into());
            }
            (&mut cold_file, receipt.shown.clone())
        } else {
            return Err(snapshot_unavailable().into());
        };
        let canonical = workspace.preflight_patch_target(target, file)?;
        Ok((canonical, plan(file, shown)?))
    }

    pub(super) fn apply_patch(
        &mut self,
        workspace: &Workspace,
        args: Value,
    ) -> Result<(Vec<FileMutation>, Value), Box<dyn Error>> {
        let args: PatchArgs = decode(args)?;
        if args.files.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "patch must contain at least one file",
            )
            .into());
        }
        // Keep original coordinates when the same snapshot appears more than once.
        struct Group {
            file: PatchFile,
            origins: Vec<(usize, usize)>,
        }
        let mut files: Vec<Group> = Vec::new();
        let mut merged = false;
        for (index, file) in args.files.into_iter().enumerate() {
            if file.changes.is_empty() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("files[{index}].changes must contain a replacement"),
                )
                .into());
            }
            let origins = (0..file.changes.len()).map(|change| (index, change));
            if let Some(existing) = files.iter_mut().find(|group| {
                group.file.path == file.path && group.file.snapshot_id == file.snapshot_id
            }) {
                existing.file.changes.extend(file.changes);
                existing.origins.extend(origins);
                merged = true;
            } else {
                files.push(Group {
                    file,
                    origins: origins.collect(),
                });
            }
        }
        let mut targets = HashSet::new();
        let mut plans = Vec::new();
        for Group { file, origins } in &files {
            let path = Path::new(&file.path);
            let (target, plan) = self
                .plan_from_snapshot(workspace, &file.path, &file.snapshot_id, |base, shown| {
                    let ranges = std::slice::from_ref(&shown);
                    workspace
                        .plan_located_edit(
                            path,
                            base,
                            file.changes.iter().map(Change::located),
                            ranges,
                        )
                        .map_err(|error| recovery::replacement(base, ranges, error))
                })
                .map_err(|error| recovery::patch(&file.path, origins, error))?;
            if !targets.insert(target) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("files[{}] repeats the same target", origins[0].0),
                )
                .into());
            }
            plans.push((file.path.clone(), plan));
        }
        let (changes, mut status) = self.publish_batch(workspace, plans)?;
        if merged {
            status["argument_adjustments"] =
                json!(["Combined repeated paths with the same snapshot before validation."]);
        }
        Ok((changes, status))
    }

    pub(super) fn apply_structural_edits(
        &mut self,
        workspace: &Workspace,
        edits: Vec<super::lsp::FileEdits>,
        bases: Vec<(String, String)>,
    ) -> Result<(Vec<FileMutation>, Value), Box<dyn Error>> {
        if edits.is_empty() || edits.len() != bases.len() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "provide one complete snapshot for every affected file",
            )
            .into());
        }
        let mut snapshots = HashMap::new();
        for (path, id) in bases {
            let target = workspace.resolve_file(Path::new(&path))?;
            if snapshots.insert(target, (path, id)).is_some() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "duplicate rename snapshot target",
                )
                .into());
            }
        }
        let mut plans = Vec::with_capacity(edits.len());
        for edit in edits {
            let target = workspace.resolve_file(&edit.path)?;
            let (path, id) = snapshots.remove(&target).ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("missing snapshot for rename target {target:?}"),
                )
            })?;
            let (_, plan) = self.plan_from_snapshot(workspace, &path, &id, |file, shown| {
                let base = file.load_for_merge(super::lsp::MAX_SOURCE)?;
                let after = edit.apply(base.text())?;
                Ok(workspace.plan_replace_edit_file(Path::new(&path), file, &after, shown)?)
            })?;
            plans.push((path, plan));
        }
        self.publish_batch(workspace, plans)
    }

    fn publish_batch(
        &mut self,
        workspace: &Workspace,
        plans: Vec<(String, PlannedEdit)>,
    ) -> Result<(Vec<FileMutation>, Value), Box<dyn Error>> {
        let mut files = plans
            .iter()
            .map(|(path, _)| path.clone())
            .collect::<Vec<_>>()
            .into_iter();
        let results = workspace.publish_planned_batch(plans)?;
        let mut confirmed = Vec::new();
        let mut written = Vec::new();
        let mut unchanged = Vec::new();
        let mut failure = None;
        for (file, result) in files.by_ref().zip(results) {
            match result {
                Ok(edit) => {
                    if edit.versions.is_some() {
                        written.push(file.clone());
                    } else {
                        unchanged.push(file.clone());
                    }
                    let (path, versions) = streamed_versions(edit);
                    confirmed.push(FileMutation {
                        path,
                        versions,
                        requested_path: file,
                    });
                }
                Err(error) => {
                    failure = Some((file, error));
                    break;
                }
            }
        }
        let confirmed_paths: HashSet<_> =
            confirmed.iter().map(|file| &file.requested_path).collect();
        self.0
            .retain(|snapshot| !confirmed_paths.contains(&snapshot.path));
        self.1
            .retain(|_, receipt| !confirmed_paths.contains(&receipt.path));
        self.2
            .retain(|snapshot| !confirmed_paths.contains(&snapshot.path));
        let status = if let Some((failed, error)) = failure {
            json!({"status":"publication_failed","written":written,"unchanged":unchanged,"failed":failed,
                "remaining":files.collect::<Vec<_>>(),"error":error.to_string()})
        } else {
            json!({"status":"applied","written":written,"unchanged":unchanged})
        };
        Ok((confirmed, status))
    }

    pub(super) fn delete(
        &mut self,
        workspace: &Workspace,
        args: Value,
    ) -> Result<FileMutation, Box<dyn Error>> {
        let args: DeleteArgs = decode(args)?;
        let index = self.snapshot_index(&args.path, &args.snapshot_id)?;
        let (path, before) =
            workspace.delete_edit_file(Path::new(&args.path), &mut self.0[index].file)?;
        self.0.remove(index);
        Ok(FileMutation {
            path,
            versions: Versions::Deleted(before),
            requested_path: args.path,
        })
    }

    pub(super) fn move_file(
        &mut self,
        workspace: &Workspace,
        args: Value,
    ) -> Result<FileMutation, Box<dyn Error>> {
        let args: MoveArgs = decode(args)?;
        let index = self.snapshot_index(&args.path, &args.snapshot_id)?;
        let (path, destination, version) = workspace.move_edit_file(
            Path::new(&args.path),
            Path::new(&args.destination),
            &mut self.0[index].file,
        )?;
        self.0.remove(index);
        Ok(FileMutation {
            path,
            versions: Versions::Moved {
                destination,
                requested_destination: args.destination,
                version,
            },
            requested_path: args.path,
        })
    }

    pub(super) fn write(
        &mut self,
        workspace: &Workspace,
        args: Value,
    ) -> Result<FileMutation, Box<dyn Error>> {
        let args: WriteArgs = decode(args)?;
        agentor_diagnostics::info!(
            event = "write_requested",
            path = args.path,
            bytes = args.text.len()
        );
        let (path, versions) = if let Some(id) = args.snapshot_id {
            let index = self.snapshot_index(&args.path, &id)?;
            let snapshot = &mut self.0[index];
            let result = workspace.replace_edit_file(
                Path::new(&args.path),
                &mut snapshot.file,
                &args.text,
                snapshot.shown.clone(),
            );
            if result.is_ok() || matches!(result, Err(MutationError::StaleRead)) {
                self.0.remove(index);
            }
            streamed_versions(result?)
        } else {
            let (path, after) = workspace
                .create_with_parents(Path::new(&args.path), args.text)?
                .into_parts();
            (path, Versions::Created(after))
        };
        Ok(FileMutation {
            path,
            versions,
            requested_path: args.path,
        })
    }
}

#[cfg(test)]
mod read_checks {
    use super::*;

    #[tokio::test]
    async fn batch_pages_original_request_order_and_keeps_each_file_cursor() {
        let dir = tempfile::tempdir().unwrap();
        let body = format!("{}\n{}\n", "é".repeat(10_000), "\t".repeat(60_000));
        for name in ["first", "second"] {
            std::fs::write(dir.path().join(name), &body).unwrap();
        }
        let workspace = Workspace::new(dir.path()).unwrap();
        let regular = format!("{}\n", "é".repeat(14_000)).repeat(2);
        std::fs::write(dir.path().join("large"), regular).unwrap();
        let paths = ["first", "missing", "first", "large", "second"];
        let mut offset = 0;
        let mut results = Vec::new();
        loop {
            let page = read_batch(&workspace, json!({"paths":paths,"offset":offset}))
                .await
                .unwrap();
            assert!(page.to_string().len() < 64 * 1024);
            let rows = page["results"].as_array().unwrap();
            assert!(!rows.is_empty());
            results.extend(rows.iter().cloned());
            let Some(next) = page["next_offset"].as_u64() else {
                break;
            };
            assert_eq!(next, offset + rows.len() as u64);
            offset = next;
        }
        assert!(offset > 0);
        assert_eq!(results.len(), paths.len());
        assert_eq!(results[0], results[2]);
        for (row, path) in results.iter().zip(paths) {
            assert_eq!(row["path"], path);
            if path == "missing" {
                assert!(row["error"].is_string());
            } else if path != "large" {
                assert_eq!(row["result"]["next_line"], 2);
                assert_eq!(row["result"]["lines"][0]["number"], 1);
                assert_eq!(row["result"]["lines"][0]["truncated"], true);
            }
        }
    }

    #[test]
    fn read_next_args_continue_the_same_snapshot_across_a_long_utf8_line() {
        let dir = tempfile::tempdir().unwrap();
        let long = "é".repeat(VIEW_BYTES);
        std::fs::write(dir.path().join("file"), format!("{long}\ntail\n")).unwrap();
        let workspace = Workspace::new(dir.path()).unwrap();
        let mut snapshots = Snapshots::default();
        let mut args = json!({"path":"file","for_edit":true,"end_line":1});
        let mut text = String::new();
        let mut snapshot = Value::Null;
        for _ in 0..4 {
            let page = snapshots
                .read(&workspace, args, true, EditFormat::Exact)
                .unwrap();
            if snapshot.is_null() {
                snapshot = page["snapshot_id"].clone();
                assert!(page["next_args"]["start_byte"].is_u64());
            }
            assert_eq!(page["snapshot_id"], snapshot);
            text.push_str(page["text"].as_str().unwrap());
            let Some(next) = page.get("next_args") else {
                assert_eq!(text, format!("{long}\n"));
                return;
            };
            assert_eq!(next["for_edit"], true);
            assert_eq!(next["end_line"], 1);
            args = next.clone();
        }
        panic!("read continuation did not finish");
    }

    #[test]
    fn read_next_args_continue_a_line_page_without_widening_the_range() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("file"), "line\n".repeat(VIEW_LINES + 2)).unwrap();
        let workspace = Workspace::new(dir.path()).unwrap();
        let mut snapshots = Snapshots::default();
        for for_edit in [false, true] {
            let end = VIEW_LINES + 1;
            let page = snapshots
                .read(
                    &workspace,
                    json!({"path":"file","for_edit":for_edit,"end_line":end}),
                    true,
                    EditFormat::Exact,
                )
                .unwrap();
            let next = &page["next_args"];
            assert_eq!(next["start_line"], end);
            assert_eq!(next["end_line"], end);
            assert!(next.get("start_byte").is_none());
            let last = snapshots
                .read(&workspace, next.clone(), true, EditFormat::Exact)
                .unwrap();
            assert!(last.get("next_args").is_none());
            if for_edit {
                assert_eq!(last["text"], "line\n");
                assert_eq!(last["snapshot_id"], page["snapshot_id"]);
            } else {
                assert_eq!(last["lines"][0]["number"], end);
            }
        }
    }

    #[test]
    fn issued_zero_snapshot_is_not_treated_as_a_placeholder() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("file"), "text").unwrap();
        let workspace = Workspace::new(dir.path()).unwrap();
        let mut snapshots = Snapshots::default();
        snapshots
            .read(
                &workspace,
                json!({"path":"file", "for_edit":true}),
                true,
                EditFormat::Exact,
            )
            .unwrap();
        snapshots.0.back_mut().unwrap().id = "0".repeat(32);
        let result = snapshots.read(
            &workspace,
            json!({"path":"file", "for_edit":false, "snapshot_id":"0".repeat(32),
                "if_unchanged":"0".repeat(32)}),
            false,
            EditFormat::Exact,
        );
        assert!(result.is_err());
    }
}

#[cfg(test)]
mod write_checks {
    use super::*;

    #[test]
    fn write_creates_parents_but_never_overwrites_or_recreates_a_snapshot() {
        let root = tempfile::tempdir().unwrap();
        let workspace = Workspace::new(root.path()).unwrap();
        let mut state = Snapshots::default();
        let path = "a/b/c";
        state
            .write(&workspace, json!({"path":path,"text":"first"}))
            .unwrap();
        for (args, code) in [
            (json!({"path":path,"text":"second"}), "already_exists"),
            (
                json!({"path":"absent/file","text":"x","snapshot_id":"0".repeat(32)}),
                "snapshot_unavailable",
            ),
            (
                json!({"path":"denied/.agentor/local/file","text":"x"}),
                "permission_denied",
            ),
            (
                json!({"path":"a/b/c/sub/file","text":"x"}),
                "not_a_directory",
            ),
        ] {
            let error = state.write(&workspace, args.clone()).err().unwrap();
            let data = file_error("write", args["path"].as_str(), error.as_ref()).unwrap();
            if matches!(code, "already_exists" | "snapshot_unavailable") {
                assert_eq!(
                    data["next_call"],
                    json!({"name":"read", "arguments":{"path":args["path"], "for_edit":true}})
                );
            } else {
                assert!(data.get("next_call").is_none());
            }
            assert_eq!(data["code"], code);
            assert!(data["error"].is_string());
            assert!(data["hint"].is_string());
        }
        assert_eq!(std::fs::read(root.path().join(path)).unwrap(), b"first");
        assert!(!root.path().join("absent").exists());
        assert!(!root.path().join("denied").exists());
    }

    #[test]
    fn existing_build_script_can_be_edited_after_rejected_write() {
        let root = tempfile::tempdir().unwrap();
        let workspace = Workspace::new(root.path()).unwrap();
        let mut state = Snapshots::default();
        let path = "crates/agentor-desktop/build.rs";
        state
            .write(&workspace, json!({"path":path,"text":"before\n"}))
            .unwrap();
        let error = state
            .write(&workspace, json!({"path":path,"text":"overwrite\n"}))
            .err()
            .unwrap();
        let write_error = file_error("write", Some(path), error.as_ref()).unwrap();
        assert_eq!(write_error["code"], "already_exists");
        assert_eq!(std::fs::read(root.path().join(path)).unwrap(), b"before\n");
        let mut args = json!({"path":path,"snapshot_id":"0".repeat(32),
            "changes":[{"old":"before", "new":"after"}]});
        let editing = || Editing {
            format: EditFormat::Exact,
            conflicts: EditConflictStrategy::default(),
        };
        let error = state
            .edit(&workspace, args.clone(), editing())
            .err()
            .unwrap();
        let data = file_error("edit", Some(path), error.as_ref()).unwrap();
        assert_eq!(data["code"], "snapshot_unavailable");
        assert_eq!(data["next_call"], write_error["next_call"]);
        assert_eq!(write_error["next_call"]["name"], "read");
        let fresh = state
            .read(
                &workspace,
                data["next_call"]["arguments"].clone(),
                true,
                EditFormat::Exact,
            )
            .unwrap();
        args["snapshot_id"] = fresh["snapshot_id"].clone();
        assert!(state.edit(&workspace, args, editing()).is_ok());
        assert_eq!(std::fs::read(root.path().join(path)).unwrap(), b"after\n");
    }
}
