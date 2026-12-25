//! Per-file sink. Summary modes never allocate source lines.
use std::{collections::VecDeque, io, path::Path};

use grep_matcher::{LineTerminator, Matcher};
use grep_searcher::{
    BinaryDetection, Searcher, SearcherBuilder, Sink, SinkContext, SinkContextKind, SinkMatch,
};

use super::{GrepLine, GrepMode, GrepOptions, GrepRow, OutputLimits, TextLine, Workspace};
use crate::text::text_line;

#[derive(Default)]
pub(super) struct FileResult {
    pub rows: Vec<GrepRow>,
    pub skipped: usize,
    pub truncated: bool,
    pub more: bool,
}

pub(super) fn file<M: Matcher>(
    workspace: &Workspace,
    path: &Path,
    matcher: &M,
    options: &GrepOptions,
    mode: GrepMode,
    skip: usize,
) -> io::Result<FileResult> {
    let limits = options.search.limits;
    let context = |n: Option<usize>| {
        if mode == GrepMode::Content {
            n.unwrap_or(options.context).min(limits.max_items)
        } else {
            0
        }
    };
    let mut sink = Hits {
        path,
        matcher,
        mode,
        skip,
        remaining: limits,
        max_line: options.max_line_bytes,
        count: 0,
        binary: false,
        pending: VecDeque::new(),
        pending_bytes: 0,
        omitted: false,
        result: FileResult::default(),
    };
    SearcherBuilder::new()
        .line_terminator(LineTerminator::crlf())
        .line_number(mode == GrepMode::Content)
        .binary_detection(BinaryDetection::quit(0))
        // Multiline needs the entire input; ordinary searches buffer a line window.
        .heap_limit(Some(if options.multiline {
            64 << 20
        } else {
            16 << 20
        }))
        .multi_line(options.multiline)
        .before_context(context(options.before_context))
        .after_context(context(options.after_context))
        .build()
        .search_reader(matcher, workspace.open_file(path)?.into_inner(), &mut sink)
        .map_err(|e| io::Error::new(e.kind(), format!("{}: {e}", path.display())))?;
    if mode != GrepMode::Content
        && !sink.binary
        && ((sink.count == 0) == (mode == GrepMode::FilesWithoutMatch))
    {
        if skip > 0 {
            sink.result.skipped = 1;
        } else if mode == GrepMode::Count {
            sink.result
                .rows
                .push(GrepRow::Count(path.into(), sink.count));
        } else {
            sink.result.rows.push(GrepRow::File(path.into()));
        }
    }
    Ok(sink.result)
}

struct Hits<'a, M> {
    path: &'a Path,
    matcher: &'a M,
    mode: GrepMode,
    skip: usize,
    count: usize,
    binary: bool,
    remaining: OutputLimits,
    max_line: Option<usize>,
    pending: VecDeque<TextLine>,
    pending_bytes: usize,
    omitted: bool,
    result: FileResult,
}

fn source(bytes: &[u8]) -> Option<&str> {
    let bytes = bytes
        .strip_suffix(b"\n")
        .map_or(bytes, |b| b.strip_suffix(b"\r").unwrap_or(b));
    text_line(bytes).ok()
}

impl<M: Matcher> Hits<'_, M> {
    fn push(&mut self, line: TextLine, matched: bool) {
        self.remaining.max_items -= 1;
        self.remaining.max_bytes -= self.path.as_os_str().len() + line.text.len();
        self.result.truncated |= line.truncated;
        self.result.rows.push(GrepRow::Line(GrepLine {
            path: self.path.into(),
            line,
            matched,
        }));
    }

    fn reserve(&mut self, bytes: usize) {
        while self.pending.len() >= self.remaining.max_items
            || self.pending_bytes > self.remaining.max_bytes.saturating_sub(bytes)
        {
            let Some(line) = self.pending.pop_front() else {
                break;
            };
            self.pending_bytes -= self.path.as_os_str().len() + line.text.len();
            self.omitted = true;
        }
    }

    fn hit(&mut self, number: usize, text: &str) -> io::Result<bool> {
        let path_len = self.path.as_os_str().len();
        let max_line = self.max_line.unwrap_or(usize::MAX);
        let wanted = text.len().min(max_line);
        if self.remaining.max_items == 0
            || self.remaining.max_bytes < path_len + wanted && !self.result.rows.is_empty()
        {
            self.result.more = true;
            return Ok(false);
        }
        self.reserve(path_len + wanted);
        self.result.truncated |= self.omitted;
        self.omitted = false;
        while let Some(line) = self.pending.pop_front() {
            self.push(line, false);
        }
        self.pending_bytes = 0;
        let capacity = self
            .remaining
            .max_bytes
            .saturating_sub(path_len)
            .min(max_line);
        if path_len > self.remaining.max_bytes {
            self.result.more = true;
            return Ok(false);
        }
        let mut byte_offset = 0;
        if text.len() > capacity
            && let Some(found) = self
                .matcher
                .find(text.as_bytes())
                .map_err(|e| io::Error::other(e.to_string()))?
            && found.end() > capacity
        {
            // A line cut by its own limit also keeps some text before the match.
            let lead = self.max_line.map_or(0, |_| capacity / 4);
            byte_offset = text.floor_char_boundary(found.start().saturating_sub(lead));
        }
        let end = text.floor_char_boundary(text.len().min(byte_offset.saturating_add(capacity)));
        self.push(
            TextLine {
                number,
                text: text[byte_offset..end].to_owned(),
                byte_offset,
                truncated: text.len() > capacity,
            },
            true,
        );
        Ok(true)
    }
}

impl<M: Matcher> Sink for Hits<'_, M> {
    type Error = io::Error;

    fn binary_data(&mut self, _: &Searcher, _: u64) -> io::Result<bool> {
        self.binary = true;
        Ok(false)
    }

    fn matched(&mut self, _: &Searcher, mat: &SinkMatch<'_>) -> io::Result<bool> {
        let first = mat.line_number().unwrap_or(1) as usize;
        for (index, bytes) in mat.lines().enumerate() {
            let Some(text) = source(bytes) else { continue };
            self.count += 1;
            match self.mode {
                GrepMode::Files | GrepMode::FilesWithoutMatch => return Ok(false),
                GrepMode::Count => continue,
                GrepMode::Content if self.result.skipped < self.skip => {
                    self.result.skipped += 1;
                    self.pending.clear();
                    self.pending_bytes = 0;
                    self.omitted = false;
                }
                GrepMode::Content => {
                    if !self.hit(first + index, text)? {
                        return Ok(false);
                    }
                }
            }
        }
        Ok(true)
    }

    fn context(&mut self, _: &Searcher, ctx: &SinkContext<'_>) -> io::Result<bool> {
        if self.result.skipped < self.skip {
            return Ok(true);
        }
        let Some(text) = source(ctx.bytes()) else {
            return Ok(true);
        };
        let end = text.floor_char_boundary(self.max_line.unwrap_or(usize::MAX).min(text.len()));
        let bytes = self.path.as_os_str().len() + end;
        if bytes > self.remaining.max_bytes || self.remaining.max_items == 0 {
            self.result.truncated = true;
            return Ok(true);
        }
        let line = TextLine {
            number: ctx.line_number().unwrap_or(1) as usize,
            text: text[..end].to_owned(),
            byte_offset: 0,
            truncated: end < text.len(),
        };
        if matches!(ctx.kind(), SinkContextKind::Before) {
            self.pending.push_back(line);
            self.pending_bytes += bytes;
            self.reserve(0);
        } else if !self.result.rows.is_empty() {
            self.push(line, false);
        }
        Ok(true)
    }
}
