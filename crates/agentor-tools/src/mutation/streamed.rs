use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::ops::Range;
use std::path::{Path, PathBuf};

use memchr::{memchr, memchr_iter, memmem::Finder};
use tempfile::{NamedTempFile, tempfile};

use super::{
    FileSnapshot, MutationError, Workspace, commit_lock, open_regular, preserve_permissions,
    stale_target,
};
use crate::{HashlineRef, Replacement, snapshot_publication::check_target, text::text_line};

const BUFFER: usize = 64 * 1024;

/// Exact disk-backed UTF-8 snapshot, bound to a workspace and target path.
#[derive(Debug)]
pub struct EditFile {
    version: EditFileVersion,
    bytes: File,
}

/// Identity of the complete observed bytes, independent of a cached copy.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct EditFileVersion {
    root: PathBuf,
    path: PathBuf,
    digest: blake3::Hash,
}

pub struct EditPage {
    pub lines: Vec<EditViewLine>,
    pub next_line: Option<usize>,
    /// Exact byte range shown by this page, including complete line endings.
    pub shown: Range<u64>,
    /// Byte offset in the first requested line, when it did not fit on the page.
    pub next_byte: Option<u64>,
}

pub struct EditViewLine {
    pub label: HashlineRef,
    /// Exact text including the line ending when complete.
    pub text: String,
    pub truncated: bool,
}

/// Literal replacement of an inclusive range of labeled lines.
pub struct LineEdit<'a> {
    pub first: &'a str,
    pub last: &'a str,
    pub new: &'a str,
}

/// Confirmed publication with exact before/after readers when the file changed.
/// Readers are positioned at the start independently of the live workspace file.
pub struct StreamEdit {
    pub path: PathBuf,
    pub versions: Option<(File, File)>,
}

pub struct PlannedEdit {
    version: EditFileVersion,
    staged: NamedTempFile,
    versions: Option<(File, File)>,
}

impl Workspace {
    /// Captures without a file-size limit using a private temporary file.
    pub fn capture_edit_file(&self, path: impl AsRef<Path>) -> Result<EditFile, MutationError> {
        self.capture_edit_file_with_limit(path.as_ref(), None)?
            .ok_or_else(|| io::Error::other("unbounded snapshot unexpectedly skipped").into())
    }

    #[cfg(feature = "builtin")]
    pub(crate) fn capture_small_edit_file(
        &self,
        path: &Path,
        limit: u64,
    ) -> Result<Option<EditFile>, MutationError> {
        self.capture_edit_file_with_limit(path, Some(limit))
    }

    fn capture_edit_file_with_limit(
        &self,
        path: &Path,
        limit: Option<u64>,
    ) -> Result<Option<EditFile>, MutationError> {
        let path = self.mutation_path(path)?;
        let (source, metadata) = open_regular(&path)?;
        if limit.is_some_and(|limit| metadata.len() > limit) {
            return Ok(None);
        }
        let mut bytes = tempfile()?;
        let mut source = source.take(limit.map_or(u64::MAX, |limit| limit.saturating_add(1)));
        let digest = capture_utf8(&mut source, &mut bytes)?;
        if limit.is_some() && source.limit() == 0 {
            return Ok(None);
        }
        agentor_diagnostics::debug!(event = "edit_snapshot_captured", backend = "streamed", path = %path.display(), bytes = bytes.metadata().ok().map(|metadata| metadata.len()));
        Ok(Some(EditFile {
            version: EditFileVersion {
                root: self.root().to_owned(),
                path,
                digest,
            },
            bytes,
        }))
    }

    /// Publishes literal unique replacements, comparing the full live file against the snapshot.
    pub fn edit_file_exact(
        &self,
        path: &Path,
        base: &mut EditFile,
        changes: &[Replacement<'_>],
    ) -> Result<StreamEdit, MutationError> {
        self.edit_file_exact_in(path, base, changes, 0..u64::MAX)
    }

    /// As `edit_file_exact`, but each unique match must be inside `shown`.
    pub fn edit_file_exact_in(
        &self,
        path: &Path,
        base: &mut EditFile,
        changes: &[Replacement<'_>],
        shown: Range<u64>,
    ) -> Result<StreamEdit, MutationError> {
        let plan = self.plan_exact_edit(path, base, changes, shown)?;
        self.publish_planned_edit(path, base, plan)
    }

    /// Validates and stages a patch without writing its target.
    pub fn plan_exact_edit(
        &self,
        path: &Path,
        base: &mut EditFile,
        changes: &[Replacement<'_>],
        shown: Range<u64>,
    ) -> Result<PlannedEdit, MutationError> {
        self.plan_located_edit(
            path,
            base,
            changes.iter().map(|change| (*change, None)),
            &[shown],
        )
    }

    /// A line anchor restricts the start of a literal match, never its contents.
    /// Every replacement must fit wholly inside one observed interval.
    pub(crate) fn plan_located_edit<'a>(
        &self,
        path: &Path,
        base: &mut EditFile,
        changes: impl Iterator<Item = (Replacement<'a>, Option<usize>)>,
        shown: &[Range<u64>],
    ) -> Result<PlannedEdit, MutationError> {
        let mut edits = Vec::new();
        for (index, (change, at_line)) in changes.enumerate() {
            let range =
                find_unique(&mut base.bytes, change.old, index, at_line).inspect_err(|error| {
                    let reason = match error {
                        MutationError::MatchNotFound { .. } => "match_not_found",
                        MutationError::EmptyMatch { .. } => "empty_match",
                        MutationError::AmbiguousMatch { .. } => "ambiguous_match",
                        _ => "snapshot_search_failed",
                    };
                    let lines = match error {
                        MutationError::AmbiguousMatch { lines, .. } => Some(*lines),
                        _ => None,
                    };
                    agentor_diagnostics::warn!(
                        event = "edit_replacement_rejected",
                        backend = "streamed",
                        reason,
                        replacement_index = index,
                        old_bytes = change.old.len(),
                        new_bytes = change.new.len(),
                        old_crlf = change.old.matches("\r\n").count(),
                        old_lf = change.old.matches('\n').count(),
                        snapshot_bytes = base.bytes.metadata().ok().map(|metadata| metadata.len()),
                        first_line = lines.map(|lines| lines[0]),
                        second_line = lines.map(|lines| lines[1]),
                    );
                })?;
            verify_shown(shown, &range, index)?;
            edits.push((range, change.new, index));
        }
        self.stage_stream_edit(path, base, edits)
    }

    /// Publishes whole-line replacements with labels bound to the full snapshot.
    pub fn edit_file_lines(
        &self,
        path: &Path,
        base: &mut EditFile,
        changes: &[LineEdit<'_>],
    ) -> Result<StreamEdit, MutationError> {
        self.edit_file_lines_in(path, base, changes, 0..u64::MAX)
    }

    /// As `edit_file_lines`, but each complete range must be inside `shown`.
    pub fn edit_file_lines_in(
        &self,
        path: &Path,
        base: &mut EditFile,
        changes: &[LineEdit<'_>],
        shown: Range<u64>,
    ) -> Result<StreamEdit, MutationError> {
        self.edit_file_lines_in_ranges(path, base, changes, &[shown])
    }

    pub(crate) fn edit_file_lines_in_ranges(
        &self,
        path: &Path,
        base: &mut EditFile,
        changes: &[LineEdit<'_>],
        shown: &[Range<u64>],
    ) -> Result<StreamEdit, MutationError> {
        let mut edits = Vec::with_capacity(changes.len());
        for (index, change) in changes.iter().enumerate() {
            let label = |label, side| {
                HashlineRef::parse_snapshot(base.version.digest, label).ok_or_else(|| io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("invalid {side} label in edit {index}; copy labels from the specified snapshot"),
                )).inspect_err(|_| agentor_diagnostics::warn!(event = "hashline_edit_rejected", backend = "streamed", replacement_index = index, side, reason = "invalid_label"))
            };
            let first = label(change.first, "first")?.number();
            let last = label(change.last, "last")?.number();
            let range = line_range(&mut base.bytes, first, last)?.ok_or_else(|| {
                agentor_diagnostics::warn!(
                    event = "hashline_edit_rejected",
                    backend = "streamed",
                    replacement_index = index,
                    first,
                    last,
                    reason = "invalid_range"
                );
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("invalid line range in edit {index}"),
                )
            })?;
            verify_shown(shown, &range, index)?;
            edits.push((range, change.new, index));
        }
        self.publish_stream_edit(path, base, edits)
    }

    /// Replaces the entire file only if the caller received all snapshot bytes.
    pub fn replace_edit_file(
        &self,
        path: &Path,
        base: &mut EditFile,
        text: &str,
        shown: Range<u64>,
    ) -> Result<StreamEdit, MutationError> {
        let plan = self.plan_replace_edit_file(path, base, text, shown)?;
        self.publish_planned_edit(path, base, plan)
    }

    /// Stages a full replacement for publication as part of a checked batch.
    pub fn plan_replace_edit_file(
        &self,
        path: &Path,
        base: &mut EditFile,
        text: &str,
        shown: Range<u64>,
    ) -> Result<PlannedEdit, MutationError> {
        let entire = 0..base.bytes.metadata()?.len();
        if shown != entire {
            return Err(MutationError::IncompleteRead);
        }
        self.stage_stream_edit(path, base, vec![(entire, text, 0)])
    }

    /// Deletes an unchanged regular file and returns its exact previous version for history.
    pub fn delete_edit_file(
        &self,
        path: &Path,
        base: &mut EditFile,
    ) -> Result<(PathBuf, File), MutationError> {
        let _commit = commit_lock()?;
        let relative = self.verify_edit_target(path, &base.version)?;
        base.bytes.rewind()?;
        let before = base.bytes.try_clone()?;
        fs::remove_file(&base.version.path)?;
        Ok((relative, before))
    }

    /// Moves an unchanged regular file without replacing an existing destination.
    pub fn move_edit_file(
        &self,
        path: &Path,
        destination: &Path,
        base: &mut EditFile,
    ) -> Result<(PathBuf, PathBuf, File), MutationError> {
        let _commit = commit_lock()?;
        let source = self.verify_edit_target(path, &base.version)?;
        let target = self.checked_new_path(destination)?;
        let destination = self.relative(&target)?.to_owned();
        base.bytes.rewind()?;
        let version = base.bytes.try_clone()?;
        super::rename::rename_noreplace(&base.version.path, &target)?;
        Ok((source, destination, version))
    }

    /// Creates one project directory; its parent must already exist.
    pub fn create_directory(&self, path: &Path) -> Result<(), MutationError> {
        let _commit = commit_lock()?;
        let target = self.checked_new_path(path)?;
        fs::create_dir(target)?;
        Ok(())
    }

    fn verify_edit_target(
        &self,
        path: &Path,
        version: &EditFileVersion,
    ) -> Result<PathBuf, MutationError> {
        version.verify_path(self, path)?;
        let relative = self.relative(&version.path)?.to_owned();
        check_target(self.root(), &relative).map_err(stale_target)?;
        let (mut live, _) = open_regular(&version.path).map_err(stale_target)?;
        if digest(&mut live)? != version.digest {
            return Err(MutationError::StaleRead);
        }
        self.check_before_write(&relative)?;
        Ok(relative)
    }

    fn checked_new_path(&self, path: &Path) -> Result<PathBuf, MutationError> {
        let target = self.mutation_path(path)?;
        let relative = self.relative(&target)?;
        match check_target(self.root(), relative) {
            Ok(()) => return Err(MutationError::AlreadyExists),
            Err(error) if error.kind() == io::ErrorKind::NotFound => (),
            Err(error) => return Err(error.into()),
        }
        self.check_before_write(relative)?;
        Ok(target)
    }

    fn publish_stream_edit(
        &self,
        path: &Path,
        base: &mut EditFile,
        edits: Vec<(Range<u64>, &str, usize)>,
    ) -> Result<StreamEdit, MutationError> {
        let plan = self.stage_stream_edit(path, base, edits)?;
        self.publish_planned_edit(path, base, plan)
    }

    fn stage_stream_edit(
        &self,
        path: &Path,
        base: &mut EditFile,
        mut edits: Vec<(Range<u64>, &str, usize)>,
    ) -> Result<PlannedEdit, MutationError> {
        base.version.verify_path(self, path)?;
        let target = &base.version.path;
        let parent = target
            .parent()
            .ok_or_else(|| io::Error::other("expected a file parent"))?;
        edits.sort_unstable_by_key(|(range, _, index)| (range.start, *index));
        let mut staged = NamedTempFile::new_in(parent)?;
        {
            let mut writer = BufWriter::new(staged.as_file_mut());
            base.bytes.rewind()?;
            let mut cursor = 0;
            for (range, new, index) in edits {
                if range.start < cursor {
                    agentor_diagnostics::warn!(
                        event = "edit_replacement_rejected",
                        backend = "streamed",
                        replacement_index = index,
                        reason = "overlapping_match"
                    );
                    return Err(MutationError::OverlappingMatch { index });
                }
                text_line(new.as_bytes())?;
                io::copy(
                    &mut (&mut base.bytes).take(range.start - cursor),
                    &mut writer,
                )?;
                writer.write_all(new.as_bytes())?;
                base.bytes.seek(SeekFrom::Start(range.end))?;
                cursor = range.end;
            }
            io::copy(&mut base.bytes, &mut writer)?;
            writer.flush()?;
        }
        let changed = digest(staged.as_file_mut())? != base.version.digest;
        let versions = if changed {
            staged.as_file().sync_all()?;
            base.bytes.rewind()?;
            let mut after = tempfile()?;
            staged.as_file_mut().rewind()?;
            io::copy(staged.as_file_mut(), &mut after)?;
            after.rewind()?;
            Some((base.bytes.try_clone()?, after))
        } else {
            None
        };

        Ok(PlannedEdit {
            version: base.version.clone(),
            staged,
            versions,
        })
    }

    /// Checks an existing target before the first write of a multi-file patch.
    pub fn preflight_patch_target(
        &self,
        path: &Path,
        base: &EditFile,
    ) -> Result<PathBuf, MutationError> {
        self.verify_edit_target(path, &base.version)?;
        Ok(base.version.path.canonicalize()?)
    }

    /// Publishes a staged plan, rechecking the actual file under the commit lock.
    pub fn publish_planned_edit(
        &self,
        path: &Path,
        base: &EditFile,
        plan: PlannedEdit,
    ) -> Result<StreamEdit, MutationError> {
        if plan.version != base.version {
            return Err(MutationError::StaleRead);
        }
        let _commit = commit_lock()?;
        self.publish_checked_plan(path, plan)
    }

    /// Check every plan under the commit lock before publishing any of them.
    /// Per-file rechecks still detect outside writes racing with publication.
    #[cfg(feature = "builtin")]
    pub(crate) fn publish_planned_batch(
        &self,
        plans: Vec<(String, PlannedEdit)>,
    ) -> Result<Vec<Result<StreamEdit, MutationError>>, MutationError> {
        let _commit = commit_lock()?;
        for (path, plan) in &plans {
            self.verify_edit_target(Path::new(path), &plan.version)?;
        }
        let mut results = Vec::with_capacity(plans.len());
        for (path, plan) in plans {
            let result = self.publish_checked_plan(Path::new(&path), plan);
            let failed = result.is_err();
            results.push(result);
            if failed {
                break;
            }
        }
        Ok(results)
    }

    fn publish_checked_plan(
        &self,
        path: &Path,
        plan: PlannedEdit,
    ) -> Result<StreamEdit, MutationError> {
        let PlannedEdit {
            version,
            staged,
            versions,
        } = plan;
        version.verify_path(self, path)?;
        let target = &version.path;
        let relative = self.relative(target)?.to_owned();
        let (mut live, metadata) = open_regular(target).map_err(stale_target)?;
        if digest(&mut live)? != version.digest {
            agentor_diagnostics::warn!(event = "file_verification_failed", backend = "streamed", path = %relative.display(), reason = "content_changed");
            return Err(MutationError::StaleRead);
        }
        drop(live);
        if versions.is_some() {
            self.check_before_write(&relative)?;
            preserve_permissions(&staged, &metadata)?;
            staged.persist(target).map_err(|error| error.error)?;
            agentor_diagnostics::info!(event = "file_published", backend = "streamed", path = %relative.display(), replaced = true);
        } else {
            agentor_diagnostics::info!(event = "file_unchanged", backend = "streamed", path = %relative.display());
        }
        Ok(StreamEdit {
            path: relative,
            versions,
        })
    }
}

impl EditFile {
    #[cfg(feature = "builtin")]
    pub(crate) fn version(&self) -> &EditFileVersion {
        &self.version
    }

    /// Loads the base only when conflict resolution needs an in-memory snapshot.
    pub fn load_for_merge(&mut self, max_bytes: usize) -> io::Result<FileSnapshot> {
        let bytes = self.bytes.metadata()?.len();
        if bytes > max_bytes as u64 {
            agentor_diagnostics::warn!(event = "edit_merge_budget_exceeded", path = %self.version.path.display(), bytes, limit_bytes = max_bytes);
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "file exceeds the automatic merge budget of {max_bytes} bytes; read the current version and retry"
                ),
            ));
        }
        self.bytes.rewind()?;
        let mut text = String::new();
        self.bytes.read_to_string(&mut text)?;
        Ok(FileSnapshot {
            root: self.version.root.clone(),
            path: self.version.path.clone(),
            text,
            strict_snapshot_path: false,
        })
    }

    /// Reads a window with a text byte budget. `start_byte` is relative to the
    /// first line and must be on a UTF-8 boundary. Continue a long line with `next_byte`.
    pub fn page(
        &mut self,
        start: usize,
        end: usize,
        start_byte: u64,
        max_lines: usize,
        max_bytes: usize,
    ) -> io::Result<EditPage> {
        if start == 0 || end < start || max_lines == 0 || max_bytes < 4 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid edit page range or budget",
            ));
        }
        self.bytes.rewind()?;
        let mut reader = BufReader::new(&mut self.bytes);
        let mut lines = Vec::new();
        for _ in 1..start {
            if reader.skip_until(b'\n')? == 0 {
                return Ok(EditPage {
                    lines,
                    next_line: None,
                    next_byte: None,
                    shown: 0..0,
                });
            }
        }
        skip_line_prefix(&mut reader, start_byte)?;
        let first_byte = reader.stream_position()?;
        let mut shown = first_byte..first_byte;
        let mut number = start;
        let mut remaining = max_bytes;
        let mut next_byte = None;
        while number <= end && lines.len() < max_lines && !reader.fill_buf()?.is_empty() {
            let mut bytes = Vec::new();
            let mut truncated = false;
            loop {
                let chunk = reader.fill_buf()?;
                if chunk.is_empty() {
                    break;
                }
                let lf = memchr(b'\n', chunk);
                let len = lf.map_or(chunk.len(), |index| index + 1);
                let keep = len.min(remaining - bytes.len());
                bytes.extend_from_slice(&chunk[..keep]);
                truncated |= keep < len;
                reader.consume(len);
                if lf.is_some() || truncated && !lines.is_empty() {
                    break;
                }
            }
            if truncated && !lines.is_empty() {
                return Ok(EditPage {
                    lines,
                    next_line: Some(number),
                    next_byte,
                    shown,
                });
            }
            remaining -= bytes.len();
            if truncated && let Err(error) = std::str::from_utf8(&bytes) {
                bytes.truncate(error.valid_up_to());
            }
            if truncated {
                next_byte = Some(start_byte + bytes.len() as u64);
            }
            shown.end += bytes.len() as u64;
            lines.push(EditViewLine {
                label: HashlineRef::for_snapshot(self.version.digest, number),
                text: String::from_utf8(bytes).map_err(io::Error::other)?,
                truncated,
            });
            number += 1;
            if truncated {
                break;
            }
        }
        let next_line = (!reader.fill_buf()?.is_empty()).then_some(number);
        Ok(EditPage {
            lines,
            next_line,
            next_byte,
            shown,
        })
    }
}

impl EditFileVersion {
    fn verify_path(&self, workspace: &Workspace, path: &Path) -> Result<(), MutationError> {
        if self.root != workspace.root()
            || workspace.mutation_path(path).map_err(stale_target)? != self.path
        {
            return Err(MutationError::StaleRead);
        }
        Ok(())
    }
}

fn verify_shown(shown: &[Range<u64>], range: &Range<u64>, index: usize) -> io::Result<()> {
    if !shown
        .iter()
        .any(|view| view.start <= range.start && range.end <= view.end)
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            OutsideSnapshot(index),
        ));
    }
    Ok(())
}

#[derive(Debug, thiserror::Error)]
#[error("replacement {0} is outside the displayed snapshot range; read that range first")]
pub(crate) struct OutsideSnapshot(pub usize);

fn skip_line_prefix(reader: &mut impl BufRead, mut bytes: u64) -> io::Result<()> {
    if bytes == 0 {
        return Ok(());
    }
    let invalid = || {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "start_byte must point to a UTF-8 character in start_line",
        )
    };
    while bytes != 0 {
        let buffer = reader.fill_buf()?;
        let skip = bytes.min(buffer.len() as u64) as usize;
        if skip == 0 || memchr(b'\n', &buffer[..skip]).is_some() {
            return Err(invalid());
        }
        reader.consume(skip);
        bytes -= skip as u64;
    }
    match reader.fill_buf()?.first() {
        Some(byte) if byte & 0xc0 != 0x80 => Ok(()),
        _ => Err(invalid()),
    }
}

fn digest(file: &mut File) -> io::Result<blake3::Hash> {
    file.rewind()?;
    let mut hash = blake3::Hasher::new();
    io::copy(file, &mut hash)?;
    Ok(hash.finalize())
}

fn capture_utf8(source: &mut impl Read, target: &mut File) -> io::Result<blake3::Hash> {
    let mut reader = BufReader::with_capacity(BUFFER, source);
    let mut hash = blake3::Hasher::new();
    let mut chunk = Vec::with_capacity(BUFFER + 3);
    loop {
        let read = reader.fill_buf()?;
        if read.is_empty() {
            break;
        }
        let len = read.len();
        chunk.extend_from_slice(read);
        reader.consume(len);
        let valid = match std::str::from_utf8(&chunk) {
            Ok(_) => chunk.len(),
            Err(error) if error.error_len().is_none() => error.valid_up_to(),
            Err(error) => return Err(io::Error::new(io::ErrorKind::InvalidData, error)),
        };
        let bytes = &chunk[..valid];
        if memchr(0, bytes).is_some() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "binary file (NUL byte)",
            ));
        }
        target.write_all(bytes)?;
        hash.update(bytes);
        chunk.drain(..valid);
    }
    text_line(&chunk)?;
    Ok(hash.finalize())
}

fn find_unique(
    file: &mut File,
    old: &str,
    index: usize,
    at_line: Option<usize>,
) -> Result<Range<u64>, MutationError> {
    if old.is_empty() {
        return Err(MutationError::EmptyMatch { index });
    }
    file.rewind()?;
    let finder = Finder::new(old.as_bytes());
    let mut reader = BufReader::with_capacity(BUFFER, file);
    let mut chunk = Vec::with_capacity(BUFFER + old.len() - 1);
    let mut offset = 0u64;
    let mut line = at_line.unwrap_or(1);
    for _ in 1..line {
        let skipped = reader.skip_until(b'\n')?;
        if skipped == 0 {
            return Err(MutationError::MatchNotFound { index });
        }
        offset += skipped as u64;
    }
    let mut found = None;
    loop {
        let read = reader.fill_buf()?;
        if read.is_empty() {
            break;
        }
        let len = read.len();
        chunk.extend_from_slice(read);
        reader.consume(len);
        // Starts on the requested line only; old may include multiple lines.
        let last_start = at_line.and_then(|_| memchr(b'\n', &chunk));
        let mut start = 0;
        while let Some(relative) = finder.find(&chunk[start..]) {
            let position = start + relative;
            if last_start.is_some_and(|end| position > end) {
                break;
            }
            let match_line = line + memchr_iter(b'\n', &chunk[..position]).count();
            if let Some((_, first_line)) = found {
                return Err(MutationError::AmbiguousMatch {
                    index,
                    lines: [first_line, match_line],
                });
            }
            found = Some((offset + position as u64, match_line));
            start = position + 1;
        }
        // Retain only starts which could not yet have formed a complete match.
        let consume = chunk.len().saturating_sub(old.len() - 1);
        if last_start.is_some_and(|end| consume > end) {
            break;
        }
        line += memchr_iter(b'\n', &chunk[..consume]).count();
        offset += consume as u64;
        chunk.drain(..consume);
    }
    found
        .map(|(start, _)| start..start + old.len() as u64)
        .ok_or(MutationError::MatchNotFound { index })
}

fn line_range(file: &mut File, first: usize, last: usize) -> io::Result<Option<Range<u64>>> {
    if first == 0 || last < first {
        return Ok(None);
    }
    file.rewind()?;
    let mut reader = BufReader::new(file);
    let mut position = 0;
    let mut start = 0;
    for number in 1..=last {
        if number == first {
            start = position;
        }
        let len = reader.skip_until(b'\n')?;
        if len == 0 {
            return Ok(None);
        }
        position += len as u64;
    }
    Ok(Some(start..position))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exact_match_and_utf8_can_cross_the_stream_buffer_boundary() -> Result<(), MutationError> {
        let directory = tempfile::tempdir()?;
        let path = Path::new("large.txt");
        let live = directory.path().join(path);
        let prefix = "a".repeat(BUFFER - 1);
        std::fs::write(&live, format!("{prefix}яanchor\r\nfooter"))?;
        let workspace = Workspace::new(directory.path())?;
        let mut base = workspace.capture_edit_file(path)?;
        let change = Replacement {
            old: "яanchor\r\n",
            new: "updated\r\n",
        };
        workspace.edit_file_exact(path, &mut base, &[change])?;
        assert_eq!(
            std::fs::read_to_string(&live)?,
            format!("{prefix}updated\r\nfooter")
        );

        std::fs::write(&live, format!("{prefix}яanchor\r\n{prefix}яanchor\r\n"))?;
        let mut base = workspace.capture_edit_file(path)?;
        assert!(matches!(
            workspace.edit_file_exact(path, &mut base, &[change]),
            Err(MutationError::AmbiguousMatch { lines: [1, 2], .. })
        ));
        Ok(())
    }

    #[cfg(feature = "builtin")]
    #[test]
    fn batch_rechecks_all_targets_after_staging_before_any_publication()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let workspace = Workspace::new(directory.path())?;
        let mut plans = Vec::new();
        for name in ["first.txt", "last.txt"] {
            let path = Path::new(name);
            fs::write(directory.path().join(path), "base\n")?;
            let mut base = workspace.capture_edit_file(path)?;
            let plan = workspace.plan_replace_edit_file(path, &mut base, "patch\n", 0..5)?;
            plans.push((name.to_owned(), plan));
        }
        fs::write(directory.path().join("last.txt"), "user\n")?;
        assert!(matches!(
            workspace.publish_planned_batch(plans),
            Err(MutationError::StaleRead)
        ));
        assert_eq!(fs::read(directory.path().join("first.txt"))?, b"base\n");
        assert_eq!(fs::read(directory.path().join("last.txt"))?, b"user\n");
        Ok(())
    }
}
