//! Stable, workspace-scoped discovery and bounded ripgrep searches.
mod scan;

use std::io;
use std::path::PathBuf;

use globset::{GlobBuilder, GlobMatcher};
use grep_matcher::Matcher;
use ignore::types::TypesBuilder;
use rayon::prelude::*;

use crate::text::{OutputLimits, TextLine};
use crate::walk::SearchWalk;
use crate::workspace::Workspace;

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct SearchOptions {
    /// Каталог поиска (или файл для grep). Пустой путь означает корень workspace.
    pub directory: PathBuf,
    pub limits: OutputLimits,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct GrepOptions {
    pub search: SearchOptions,
    /// Patterns relative to the search directory or selected file's parent. Exclusions win.
    pub include: Vec<String>,
    pub exclude: Vec<String>,
    pub file_type: Option<String>,
    pub literal: bool,
    pub case_insensitive: bool,
    pub smart_case: bool,
    pub word: bool,
    pub multiline: bool,
    pub pcre2: bool,
    pub context: usize,
    pub before_context: Option<usize>,
    pub after_context: Option<usize>,
    /// Longest text returned for one line. A longer matching line is cut around its
    /// first match. `None` leaves only the page budget.
    pub max_line_bytes: Option<usize>,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
#[cfg_attr(
    feature = "builtin",
    derive(serde::Deserialize),
    serde(rename_all = "snake_case")
)]
pub enum GrepMode {
    #[default]
    Content,
    Files,
    Count,
    FilesWithoutMatch,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct GrepLine {
    pub path: PathBuf,
    pub line: TextLine,
    pub matched: bool,
}

#[derive(Debug)]
pub enum GrepRow {
    Line(GrepLine),
    File(PathBuf),
    Count(PathBuf, usize),
}

#[derive(Debug, Default)]
pub struct GrepPage {
    pub rows: Vec<GrepRow>,
    /// Includes omissions within a line or context window.
    pub truncated: bool,
    /// Counts matching lines (not context) or files, depending on mode.
    pub next_offset: Option<usize>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SearchResult<T> {
    pub items: Vec<T>,
    pub truncated: bool,
}

impl Workspace {
    /// Ищет обычные файлы в стабильном порядке с учётом вложенных `.gitignore`.
    pub fn glob(&self, pattern: &str, options: SearchOptions) -> io::Result<SearchResult<PathBuf>> {
        let matcher = file_matcher(pattern)?;
        let mut walk = SearchWalk::new(self, &options.directory, Some(matcher))?;
        let mut result = SearchResult {
            items: Vec::new(),
            truncated: false,
        };
        let mut remaining_bytes = options.limits.max_bytes;
        while let Some(relative) = walk.next_file()? {
            let bytes = relative.as_os_str().len();
            if result.items.len() >= options.limits.max_items || bytes > remaining_bytes {
                result.truncated = true;
                break;
            }
            remaining_bytes -= bytes;
            result.items.push(relative);
        }
        Ok(result)
    }

    /// Single-pattern content search, without pagination.
    pub fn grep(&self, pattern: &str, options: GrepOptions) -> io::Result<SearchResult<GrepLine>> {
        let page = self.grep_page(&[pattern], &options, GrepMode::Content, 0)?;
        Ok(SearchResult {
            items: page
                .rows
                .into_iter()
                .filter_map(|row| match row {
                    GrepRow::Line(line) => Some(line),
                    _ => None,
                })
                .collect(),
            truncated: page.truncated,
        })
    }

    /// ORs patterns. Resume with the same query and the returned offset on a stable tree.
    pub fn grep_page(
        &self,
        patterns: &[&str],
        options: &GrepOptions,
        mode: GrepMode,
        offset: usize,
    ) -> io::Result<GrepPage> {
        if patterns.is_empty() || options.search.limits.max_items == 0 {
            return Err(invalid_pattern("expected a pattern and a positive limit"));
        }
        if options.pcre2 {
            let matcher = grep_pcre2::RegexMatcherBuilder::new()
                .caseless(options.case_insensitive)
                .case_smart(options.smart_case)
                .fixed_strings(options.literal)
                .word(options.word)
                .multi_line(true)
                .crlf(true)
                .ucp(true)
                .jit_if_available(true)
                .build_many(patterns)
                .map_err(invalid_pattern)?;
            self.scan(&matcher, options, mode, offset)
        } else {
            let mut builder = grep_regex::RegexMatcherBuilder::new();
            builder
                .case_insensitive(options.case_insensitive)
                .case_smart(options.smart_case)
                .fixed_strings(options.literal)
                .word(options.word)
                .multi_line(true)
                .crlf(true);
            if options.multiline {
                builder.line_terminator(None);
            }
            let matcher = builder.build_many(patterns).map_err(invalid_pattern)?;
            self.scan(&matcher, options, mode, offset)
        }
    }

    fn scan<M: Matcher + Sync>(
        &self,
        matcher: &M,
        options: &GrepOptions,
        mode: GrepMode,
        offset: usize,
    ) -> io::Result<GrepPage> {
        let directory = &options.search.directory;
        let scope = self.resolve(directory)?;
        let file_scope = std::fs::metadata(&scope)?.is_file();
        let mut walk = if file_scope {
            SearchWalk::file(self, directory)?
        } else {
            SearchWalk::new(self, directory, None)?
        };
        let scope = if file_scope {
            scope
                .parent()
                .ok_or_else(|| io::Error::other("search file has no parent"))?
                .to_path_buf()
        } else {
            scope
        };
        let masks = |patterns: &[String]| {
            patterns
                .iter()
                .map(|p| file_matcher(p))
                .collect::<io::Result<Vec<_>>>()
        };
        let include = masks(&options.include)?;
        let exclude = masks(&options.exclude)?;
        let types = options
            .file_type
            .as_ref()
            .map(|name| {
                TypesBuilder::new()
                    .add_defaults()
                    .select(name)
                    .build()
                    .map_err(invalid_pattern)
            })
            .transpose()?;
        let mut page = GrepPage::default();
        let mut skip = offset;
        let mut consumed = 0;
        let mut bytes = options.search.limits.max_bytes;
        // Bound speculative I/O and memory. Rayon preserves indexed batch order.
        let width = rayon::current_num_threads().min(if options.multiline { 2 } else { 16 });
        let mut discover = |size: usize| -> io::Result<Vec<PathBuf>> {
            let mut batch = Vec::new();
            while batch.len() < size {
                let Some(path) = walk.next_file()? else { break };
                let full = self.root().join(&path);
                let local = full.strip_prefix(&scope).map_err(io::Error::other)?;
                if (include.is_empty() || include.iter().any(|m| m.is_match(local)))
                    && !exclude.iter().any(|m| m.is_match(local))
                    && types
                        .as_ref()
                        .is_none_or(|t| t.matched(local, false).is_whitelist())
                {
                    batch.push(path);
                }
            }
            Ok(batch)
        };
        // While seeking an offset, only one file knows how much remains to skip.
        // Otherwise overlap directory traversal with the current parallel scan.
        let mut batch = discover(if skip == 0 { width } else { 1 })?;
        while !batch.is_empty() {
            let (results, next) = rayon::join(
                || {
                    batch
                        .par_iter()
                        .map(|path| scan::file(self, path, matcher, options, mode, skip))
                        .collect::<Vec<_>>()
                },
                || discover(if skip == 0 { width } else { 1 }),
            );
            for result in results {
                let file = result?;
                skip -= file.skipped;
                page.truncated |= file.truncated;
                for row in file.rows {
                    let (size, hit) = match &row {
                        GrepRow::Line(l) => {
                            (l.path.as_os_str().len() + l.line.text.len(), l.matched)
                        }
                        GrepRow::File(p) | GrepRow::Count(p, _) => (p.as_os_str().len(), true),
                    };
                    if page.rows.len() >= options.search.limits.max_items || size > bytes {
                        page.truncated = true;
                        if !hit {
                            continue;
                        }
                        if consumed > 0 {
                            page.next_offset = Some(offset + consumed);
                        }
                        return Ok(page);
                    }
                    bytes -= size;
                    consumed += usize::from(hit);
                    page.rows.push(row);
                }
                if file.more {
                    page.truncated = true;
                    if consumed > 0 {
                        page.next_offset = Some(offset + consumed);
                    }
                    return Ok(page);
                }
            }
            batch = next?;
        }
        Ok(page)
    }
}

fn file_matcher(pattern: &str) -> io::Result<GlobMatcher> {
    // Bare globs match basenames at any depth. Preserve explicit anchoring (./*.rs).
    let recursive;
    let pattern = if !pattern.is_empty() && !pattern.contains(std::path::is_separator) {
        recursive = format!("**/{pattern}");
        &recursive
    } else {
        pattern.strip_prefix("./").unwrap_or(pattern)
    };
    GlobBuilder::new(pattern)
        .literal_separator(true)
        .backslash_escape(false)
        .build()
        .map(|glob| glob.compile_matcher())
        .map_err(invalid_pattern)
}

fn invalid_pattern(error: impl Into<Box<dyn std::error::Error + Send + Sync>>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, error)
}
