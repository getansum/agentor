use std::{
    collections::{HashMap, HashSet},
    error::Error,
    fs::File,
    io,
    path::{Path, PathBuf},
};

use crate::{
    DirectoryEntryKind, EditFile, MutationError, OutputLimits, PlannedEdit, ReadOptions,
    ReadResult, Replacement, StreamEdit, Workspace,
};
use agentor_config::EditFormat;
use serde::Deserialize;
use serde_json::{Value, json};

use super::{Editing, Tool, decode, hashline};

mod nearest;
mod recovery;
#[cfg(test)]
mod tests;

const VIEW_BYTES: usize = 48 * 1024;
const VIEW_LINES: usize = 1000;
/// Largest file whose complete version is remembered after a read. Larger files
/// can still be read and edited, but not replaced, moved or deleted as a whole.
const TRACKED_BYTES: u64 = 64 * 1024 * 1024;
/// Budget for the text the model sees, not for the JSON around it.
const BATCH_PAGE_BYTES: usize = 32 * 1024;
const BATCH_FILE_BYTES: usize = 8 * 1024;
const BATCH_FILE_LINES: usize = 200;
const BATCH_PATH_BYTES: usize = 4 * 1024;

pub(super) fn read_definition(format: EditFormat) -> Value {
    let labels = match format {
        EditFormat::Exact => "",
        EditFormat::Hashline => " Lines carry labels that edit uses.",
    };
    json!({
        "name":Tool::Read.name(),
        "description":format!("Read a UTF-8 file by inclusive 1-based line range, or list a directory.{labels} If next_args is present, pass it verbatim to read for the next page. Use read_batch for several files. Also reads outside the workspace by absolute or ~/ path, the operator may be asked. * stands for an unknown part of a name if one path matches: ~/.cargo/registry/src/*/serde-1.*/src/lib.rs. Max {VIEW_LINES} lines/{VIEW_BYTES} bytes per page."),
        "parameters":{
            "type":"object", "required":["path"], "additionalProperties":false,
            "properties":{"path":{"type":"string"}, "start_line":{"type":"integer","minimum":1}, "end_line":{"type":"integer","minimum":1}, "after":{"type":"string"}, "start_byte":{"type":"integer","minimum":0,"description":"UTF-8 byte offset within start_line; use next_args."}}
        }
    })
}

pub(super) fn read_batch_definition() -> Value {
    json!({
        "name":Tool::ReadBatch.name(),
        "description":format!("Read UTF-8 files in order, also outside the workspace by absolute or ~/ path, same 1-based inclusive range, up to {BATCH_FILE_LINES} lines/{BATCH_FILE_BYTES} bytes each; read shows more of one file. Continue the batch at next_offset using the same paths and range. Use result.next_args with read for one file. partial:true indicates per-path errors; successful rows remain usable."),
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
        "properties":{"old":{"type":"string","minLength":1},"new":{"type":"string"},"at_line":{"type":"integer","minimum":1,"description":"Require exactly one literal old starting on this 1-based line of the current file. No fallback."}}});
    let (description, change_schema) = match format {
        EditFormat::Exact => (
            "Apply exact, non-overlapping replacements to an existing UTF-8 file. Each old must match the current file exactly once, or start on at_line. The file is checked again before writing; nothing is written if any change fails.",
            exact_change.clone(),
        ),
        EditFormat::Hashline => hashline::definition(),
    };
    [
        json!({
            "name":Tool::Write.name(), "description":"Create a UTF-8 file and missing parent directories. Replacing an existing file requires that its current version was read in this session; otherwise the call is rejected with a read hint.", "parameters":{
                "type":"object", "required":["path","text"], "additionalProperties":false,
                "properties":{"path":{"type":"string"}, "text":{"type":"string"}}
            }
        }),
        json!({
            "name":Tool::Edit.name(), "description": description, "parameters":{
                "type":"object", "required":["path","changes"], "additionalProperties":false,
                "properties":{"path":{"type":"string"},
                    "changes":{"type":"array","minItems":1,"items":change_schema}}
            }
        }),
        json!({"name":Tool::ApplyPatch.name(), "description":"Apply exact replacements to several existing UTF-8 files. Every replacement is checked before the first write. A publication failure reports which paths were written.", "parameters":{
            "type":"object", "required":["files"], "additionalProperties":false,
            "properties":{"files":{"type":"array","minItems":1,"items":{
                "type":"object", "required":["path","changes"], "additionalProperties":false,
                "properties":{"path":{"type":"string"},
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
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PathArgs {
    path: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct MoveArgs {
    path: String,
    destination: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EditArgs {
    path: String,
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
    changes: Vec<Change>,
}

/// What this session knows about the complete bytes of one file.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Seen {
    /// The version this session read, wrote or edited last.
    Version(blake3::Hash),
    /// Read, but larger than [`TRACKED_BYTES`], so its version is not kept.
    Untracked,
}

/// Per-session memory of file versions, keyed by canonical path. `edit` applies
/// exact replacements to the live file and needs none of it. Replacing, moving
/// or deleting a whole file requires the current version to be known, which
/// keeps changes made elsewhere since the last read from being overwritten.
#[derive(Default)]
pub(super) struct Files {
    seen: HashMap<PathBuf, Seen>,
}

/// A confirmed filesystem operation and the versions available for history recording.
pub struct FileMutation {
    pub path: PathBuf,
    pub versions: Versions,
    requested_path: String,
    /// Labeled lines of the new version, only in the Hashline format.
    lines: Vec<Value>,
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
        let mut output = json!({"status":status, "path":self.requested_path});
        if !self.lines.is_empty() {
            output["lines"] = json!(self.lines);
        }
        output
    }
}

#[derive(Debug, thiserror::Error)]
#[error("target exists but its current version has not been read in this session")]
struct Unread;

#[derive(Debug, thiserror::Error)]
#[error("file exceeds the {TRACKED_BYTES} bytes tracked for whole-file operations")]
struct Untracked;

impl Files {
    fn remember(&mut self, path: PathBuf, seen: Seen) {
        self.seen.insert(path, seen);
    }

    fn forget(&mut self, path: &Path) {
        self.seen.remove(path);
    }

    /// Admits a whole-file operation only against the version this session knows.
    fn require_current(&self, path: &Path, live: blake3::Hash) -> Result<(), MutationError> {
        match self.seen.get(path) {
            Some(Seen::Version(known)) if *known == live => Ok(()),
            Some(Seen::Version(_)) => Err(MutationError::StaleRead),
            Some(Seen::Untracked) => {
                Err(io::Error::new(io::ErrorKind::InvalidInput, Untracked).into())
            }
            None => Err(io::Error::new(io::ErrorKind::InvalidInput, Unread).into()),
        }
    }

    /// Resolve the path the host needs approval to delete, before any change.
    pub(super) fn deletion_target(
        &self,
        workspace: &Workspace,
        args: &serde_json::Map<String, Value>,
    ) -> Result<PathBuf, Box<dyn Error>> {
        let args: PathArgs = decode(Value::Object(args.clone()))?;
        Ok(workspace.file_tool_path(Path::new(&args.path))?)
    }

    pub(super) fn read(
        &mut self,
        workspace: &Workspace,
        mut args: Value,
        can_edit: bool,
        format: EditFormat,
    ) -> Result<Value, Box<dyn Error>> {
        let mut adjustments = Vec::new();
        if let Some(fields) = args.as_object_mut()
            && fields.get("start_byte") == Some(&json!(0))
        {
            fields.remove("start_byte");
            adjustments.push("Ignored zero byte offset.");
        }
        let mut args: ReadArgs = decode(args)?;
        agentor_diagnostics::info!(
            event = "read_requested",
            path = args.path,
            start_line = args.start_line,
            end_line = args.end_line
        );
        if args.start_byte.unwrap_or(0) == 0
            && normalize_line_range(&mut args.start_line, &mut args.end_line)
        {
            adjustments.push("Swapped reversed line bounds. If end_line was intended as a count, request the intended range explicitly.");
        }
        if args.after.as_deref() == Some("") {
            args.after = None;
            adjustments.push("Ignored empty directory cursor.");
        }
        if args.after.is_some()
            && (args.start_line.is_some() || args.end_line.is_some() || args.start_byte.is_some())
        {
            return Err(invalid_read_options().into());
        }
        if args.start_byte.is_some() && args.start_line.is_none() {
            return Err(invalid_read_options().into());
        }
        // Results, cursors and later edits name the real file.
        let target = workspace
            .wildcard_target(Path::new(&args.path))
            .map_err(|error| recovery::missing(workspace, &args.path, error.into()))?;
        if let Some(target) = &target {
            args.path = target.to_string_lossy().into_owned();
        }
        let mut output = if let Some(directory) = read_directory(workspace, &args)
            .map_err(|error| recovery::missing(workspace, &args.path, error.into()))?
        {
            directory
        } else if can_edit && format == EditFormat::Hashline {
            self.labeled_page(workspace, &args)?
        } else {
            self.text_page(workspace, &args, can_edit)?
        };
        if let Some(after) = output["next_after"].as_str() {
            output["next_args"] = json!({"path":args.path,"after":after});
        } else if output.get("next_args").is_none()
            && let Some(line) = output["next_line"].as_u64()
            && args.end_line.is_none_or(|end| line <= end as u64)
        {
            let mut next = json!({"path":args.path,"start_line":line});
            if let Some(byte) = output["next_byte"].as_u64() {
                next["start_byte"] = json!(byte);
            }
            if let Some(end) = args.end_line {
                next["end_line"] = json!(end);
            }
            output["next_args"] = next;
        }
        if target.is_some() {
            output["path"] = json!(args.path);
        }
        if !adjustments.is_empty() {
            output["argument_adjustments"] = json!(adjustments);
        }
        Ok(output)
    }

    /// Ordinary pages come straight from the file. In a session that can edit,
    /// the complete version is remembered for later whole-file operations.
    fn text_page(
        &mut self,
        workspace: &Workspace,
        args: &ReadArgs,
        can_edit: bool,
    ) -> Result<Value, Box<dyn Error>> {
        let output = read_lines(workspace, args)
            .map_err(|error| recovery::missing(workspace, &args.path, error.into()))?;
        if can_edit
            && let Ok((target, version)) =
                workspace.version_identity(Path::new(&args.path), TRACKED_BYTES)
        {
            self.remember(target, version.map_or(Seen::Untracked, Seen::Version));
        }
        Ok(output)
    }

    /// Hashline pages carry labels bound to the complete captured version.
    fn labeled_page(
        &mut self,
        workspace: &Workspace,
        args: &ReadArgs,
    ) -> Result<Value, Box<dyn Error>> {
        let start = args.start_line.unwrap_or(1);
        let mut file = self.capture(workspace, &args.path)?;
        let page = file.page(
            start,
            args.end_line.unwrap_or(usize::MAX),
            args.start_byte.unwrap_or(0),
            VIEW_LINES,
            VIEW_BYTES,
        )?;
        capture_read(page.lines.iter().map(|line| line.text.as_str()));
        self.remember(
            file.version().path().to_path_buf(),
            Seen::Version(file.version().digest()),
        );
        let mut output = json!({"lines": hashline::lines(page.lines), "next_line": page.next_line});
        if let Some(next_byte) = page.next_byte {
            // A long line continues on this page's starting line, regardless of EOF.
            output["next_line"] = json!(start);
            output["next_byte"] = json!(next_byte);
        }
        report_total(&mut output, file.line_count()?);
        Ok(output)
    }

    fn capture(&self, workspace: &Workspace, path: &str) -> Result<EditFile, Box<dyn Error>> {
        workspace
            .capture_edit_file(Path::new(path))
            .map_err(|error| recovery::missing(workspace, path, error.into()))
    }

    pub(super) fn edit(
        &mut self,
        workspace: &Workspace,
        args: Value,
        editing: Editing,
    ) -> Result<FileMutation, Box<dyn Error>> {
        let args: EditArgs = decode(args)?;
        agentor_diagnostics::info!(event = "edit_requested", path = args.path, replacements = args.changes.len(), format = ?editing.format);
        if args.changes.is_empty() {
            agentor_diagnostics::warn!(event = "edit_rejected", reason = "empty_changes");
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "edit requires at least one change",
            )
            .into());
        }
        let path = Path::new(&args.path);
        let mut base = self.capture(workspace, &args.path)?;
        let target = base.version().path().to_path_buf();
        let mut line_changes = Vec::new();
        let result = match editing.format {
            EditFormat::Exact => {
                #[derive(Deserialize)]
                struct ExactChanges {
                    changes: Vec<Change>,
                }
                let ExactChanges { changes } = decode(json!({"changes":args.changes}))?;
                workspace
                    .plan_located_edit(path, &mut base, changes.iter().map(Change::located))
                    .and_then(|plan| workspace.publish_planned_edit(path, &base, plan))
                    .map_err(|error| recovery::replacement(&mut base, error, &changes))
            }
            EditFormat::Hashline => {
                line_changes = hashline::decode_changes(args.changes)?;
                workspace
                    .edit_file_lines(path, &mut base, &hashline::line_edits(&line_changes))
                    .map_err(|error| recovery::replacement(&mut base, error, &[]))
            }
        }?;
        // The edit is already published: without fresh labels the model reads the file again.
        let lines = if line_changes.is_empty() {
            Vec::new()
        } else {
            workspace
                .capture_edit_file(path)
                .ok()
                .filter(|file| file.version().digest() == result.after)
                .and_then(|mut file| hashline::fresh_lines(&mut file, &line_changes).ok())
                .unwrap_or_default()
        };
        // The session produced these bytes from a version it matched exactly.
        self.remember(target, Seen::Version(result.after));
        let path = result.path.clone();
        Ok(FileMutation {
            lines,
            path,
            versions: streamed_versions(result),
            requested_path: args.path,
        })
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
        // Keep original coordinates when the same path appears more than once.
        struct Group {
            path: String,
            changes: Vec<Change>,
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
            let origins = (0..file.changes.len())
                .map(|change| (index, change))
                .collect();
            if let Some(existing) = files.iter_mut().find(|group| group.path == file.path) {
                existing.changes.extend(file.changes);
                existing.origins.extend(origins);
                merged = true;
            } else {
                files.push(Group {
                    path: file.path,
                    changes: file.changes,
                    origins,
                });
            }
        }
        let mut targets = HashSet::new();
        let mut plans = Vec::new();
        for group in &files {
            let mut base = self
                .capture(workspace, &group.path)
                .map_err(|error| recovery::patch(&group.path, &group.origins, error))?;
            let plan = workspace
                .plan_located_edit(
                    Path::new(&group.path),
                    &mut base,
                    group.changes.iter().map(Change::located),
                )
                .map_err(|error| {
                    recovery::patch(
                        &group.path,
                        &group.origins,
                        recovery::replacement(&mut base, error, &group.changes),
                    )
                })?;
            if !targets.insert(base.version().path().to_path_buf()) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("files[{}] repeats the same target", group.origins[0].0),
                )
                .into());
            }
            plans.push((group.path.clone(), plan));
        }
        let (changes, mut status) = self.publish_batch(workspace, plans)?;
        if merged {
            status["argument_adjustments"] = json!(["Combined repeated paths before validation."]);
        }
        Ok((changes, status))
    }

    /// Apply language-server edits to the live files, checking every version
    /// before the first write.
    pub(super) fn apply_structural_edits(
        &mut self,
        workspace: &Workspace,
        edits: Vec<super::lsp::FileEdits>,
    ) -> Result<(Vec<FileMutation>, Value), Box<dyn Error>> {
        if edits.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "rename returned no file edits",
            )
            .into());
        }
        let mut targets = HashSet::new();
        let mut plans = Vec::with_capacity(edits.len());
        for edit in edits {
            if !targets.insert(workspace.resolve_file(&edit.path)?) {
                return Err(
                    io::Error::new(io::ErrorKind::InvalidInput, "duplicate rename target").into(),
                );
            }
            let mut base = self.capture(workspace, &edit.path.to_string_lossy())?;
            let source = base.load_for_merge(super::lsp::MAX_SOURCE)?;
            let after = edit.apply(source.text())?;
            let plan = workspace.plan_replace_edit_file(&edit.path, &mut base, &after)?;
            plans.push((
                workspace
                    .relative(&edit.path)?
                    .to_string_lossy()
                    .into_owned(),
                plan,
            ));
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
                    if let Ok((target, _)) = workspace.version_identity(Path::new(&file), u64::MAX)
                    {
                        self.remember(target, Seen::Version(edit.after));
                    }
                    let path = edit.path.clone();
                    confirmed.push(FileMutation {
                        lines: Vec::new(),
                        path,
                        versions: streamed_versions(edit),
                        requested_path: file,
                    });
                }
                Err(error) => {
                    failure = Some((file, error));
                    break;
                }
            }
        }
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
        let args: PathArgs = decode(args)?;
        let mut base = self.capture(workspace, &args.path)?;
        let target = base.version().path().to_path_buf();
        self.require_current(&target, base.version().digest())?;
        let (path, before) = workspace.delete_edit_file(Path::new(&args.path), &mut base)?;
        self.forget(&target);
        Ok(FileMutation {
            lines: Vec::new(),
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
        let mut base = self.capture(workspace, &args.path)?;
        let target = base.version().path().to_path_buf();
        let digest = base.version().digest();
        self.require_current(&target, digest)?;
        let (path, destination, version) = workspace.move_edit_file(
            Path::new(&args.path),
            Path::new(&args.destination),
            &mut base,
        )?;
        self.forget(&target);
        // The bytes are unchanged, so the session still knows this version.
        if let Ok(moved) = workspace.mutation_path(Path::new(&args.destination)) {
            self.remember(moved, Seen::Version(digest));
        }
        Ok(FileMutation {
            lines: Vec::new(),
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
        let path = PathBuf::from(&args.path);
        let mut base = match workspace.capture_edit_file(&path) {
            Ok(base) => base,
            Err(MutationError::Io(error)) if error.kind() == io::ErrorKind::NotFound => {
                return self.create(workspace, &path, args.path, args.text);
            }
            Err(error) => return Err(recovery::missing(workspace, &args.path, error.into())),
        };
        let target = base.version().path().to_path_buf();
        self.require_current(&target, base.version().digest())?;
        let result = workspace.replace_edit_file(&path, &mut base, &args.text)?;
        self.remember(target, Seen::Version(result.after));
        let path = result.path.clone();
        Ok(FileMutation {
            lines: Vec::new(),
            path,
            versions: streamed_versions(result),
            requested_path: args.path,
        })
    }

    fn create(
        &mut self,
        workspace: &Workspace,
        path: &Path,
        requested: String,
        text: String,
    ) -> Result<FileMutation, Box<dyn Error>> {
        let (path, after) = workspace.create_with_parents(path, text)?.into_parts();
        // The session wrote every byte, so it knows this version.
        if let Ok(target) = workspace.mutation_path(Path::new(&requested)) {
            self.remember(target, Seen::Version(blake3::hash(after.as_bytes())));
        }
        Ok(FileMutation {
            lines: Vec::new(),
            path,
            versions: Versions::Created(after),
            requested_path: requested,
        })
    }
}

fn streamed_versions(edit: StreamEdit) -> Versions {
    edit.versions
        .map_or(Versions::Unchanged, |(before, after)| {
            Versions::Streamed(before, after)
        })
}

fn read_directory(workspace: &Workspace, args: &ReadArgs) -> io::Result<Option<Value>> {
    let Some(page) = workspace.read_directory(Path::new(&args.path), args.after.as_deref())? else {
        return Ok(None);
    };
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
    Ok(Some(
        json!({"entries":entries,"next_after":page.next_after}),
    ))
}

fn read_lines(workspace: &Workspace, args: &ReadArgs) -> io::Result<Value> {
    let offset =
        usize::try_from(args.start_byte.unwrap_or_default()).map_err(|_| invalid_read_options())?;
    let result = workspace.read_from(
        Path::new(&args.path),
        ReadOptions {
            start_line: args.start_line,
            end_line: args.end_line,
            limits: OutputLimits {
                max_items: VIEW_LINES,
                max_bytes: VIEW_BYTES,
            },
            count_lines: true,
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
        "line and byte options apply to files; after is only for directories; start_byte requires start_line. Use only cursors returned by read.",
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
    // A path without a single match keeps its spelling and fails in its own row.
    for path in &mut args.paths {
        if let Ok(Some(target)) = workspace.wildcard_target(Path::new(&*path)) {
            *path = target.to_string_lossy().into_owned();
        }
    }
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
        limits: OutputLimits {
            max_items: BATCH_FILE_LINES,
            max_bytes: BATCH_FILE_BYTES,
        },
        count_lines: true,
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
            let row = batch_row(workspace, path, args.end_line, result);
            let size = shown_bytes(&row);
            values.entry(path).or_insert((row, size))
        };
        // One row is bounded by the per-file limits, so a page always advances.
        if *size > remaining && !page.is_empty() {
            break;
        }
        remaining = remaining.saturating_sub(*size);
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

/// Size of a row as the model sees it: numbered source lines without JSON syntax.
/// Text with control characters is still shown escaped.
fn shown_bytes(row: &Value) -> usize {
    const LINE_OVERHEAD: usize = 8;
    let Some(lines) = row["result"]["lines"].as_array() else {
        return row.to_string().len();
    };
    let text: usize = lines
        .iter()
        .map(|line| {
            let text = line["text"].as_str().unwrap_or_default();
            LINE_OVERHEAD
                + if text.chars().any(|ch| ch.is_control() && ch != '\t') {
                    line["text"].to_string().len()
                } else {
                    text.len()
                }
        })
        .sum();
    let path = row["path"].as_str().map_or(0, str::len);
    // The path is repeated in the heading, the file line and next_args.
    text + 3 * path + 128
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

/// A page that reaches the end already shows the last line number. The total helps
/// when more lines follow or the range starts past the end.
fn report_total(output: &mut Value, total: usize) {
    let past_end = output["lines"].as_array().is_some_and(Vec::is_empty) && total > 0;
    if past_end || !output["next_line"].is_null() {
        output["total_lines"] = json!(total);
    }
}

fn read_output(path: &str, end_line: Option<usize>, result: ReadResult) -> Value {
    // Ordinary reads strip terminators, unlike hashline pages.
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
    if let Some(total) = result.total_lines {
        report_total(&mut output, total);
    }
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
    let reread = "Read the file, then repeat the call with the same arguments.";
    let (code, hint) = match error.downcast_ref::<MutationError>() {
        Some(StaleRead) => (
            "stale_read",
            "The file changed since it was read or while it was being changed. Read it again, then repeat the call.",
        ),
        Some(AlreadyExists) if matches!(tool, Tool::Write) => (
            "already_exists",
            "The file was created concurrently. Read it, then replace it.",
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
            "Use unique non-overlapping fragments of the current file; at_line selects one match.",
        ),
        other => {
            let io = match other {
                Some(Io(e)) => e,
                _ => error.downcast_ref::<io::Error>()?,
            };
            if io.get_ref().is_some_and(|e| e.is::<Unread>()) {
                ("unread", reread)
            } else if io.get_ref().is_some_and(|e| e.is::<Untracked>()) {
                (
                    "file_too_large",
                    "Use edit for targeted changes to this file.",
                )
            } else {
                match io.kind() {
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
                    io::ErrorKind::InvalidData => {
                        ("invalid_data", "Use UTF-8 text without NUL bytes.")
                    }
                    _ => ("io_error", "Check the path and filesystem before retrying."),
                }
            }
        }
    };
    let mut data = json!({"error":error.to_string(), "code":code, "hint":hint});
    if let Some(path) = path
        && matches!(
            (tool, code),
            (
                Tool::Write | Tool::Move | Tool::Delete,
                "unread" | "stale_read" | "already_exists"
            ) | (Tool::Edit, "stale_read")
        )
    {
        data["next_call"] = json!({"name":"read", "arguments":{"path":path}});
    }
    Some(data)
}
