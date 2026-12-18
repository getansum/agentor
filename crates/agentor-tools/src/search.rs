use std::collections::VecDeque;
use std::io::{self, BufRead};
use std::path::{Path, PathBuf};

use globset::{GlobBuilder, GlobMatcher};
use regex::RegexBuilder;

use crate::text::{OutputLimits, TextLine, text_line};
use crate::walk::SearchWalk;
use crate::workspace::Workspace;

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct SearchOptions {
    /// Каталог поиска. Пустой путь означает корень workspace.
    pub directory: PathBuf,
    pub limits: OutputLimits,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct GrepOptions {
    pub search: SearchOptions,
    /// Шаблон пути относительно каталога поиска, как в `glob`.
    pub include: Option<String>,
    /// Искать буквальную строку вместо регулярного выражения.
    pub literal: bool,
    pub case_insensitive: bool,
    /// Число соседних строк с каждой стороны совпадения.
    pub context: usize,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct GrepLine {
    /// Путь относительно workspace.
    pub path: PathBuf,
    pub line: TextLine,
    /// `false` для строк контекста.
    pub matched: bool,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SearchResult<T> {
    pub items: Vec<T>,
    /// Лимит выдачи скрыл запись или часть строки.
    pub truncated: bool,
}

impl<T> SearchResult<T> {
    fn new() -> Self {
        Self {
            items: Vec::new(),
            truncated: false,
        }
    }
}

impl Workspace {
    /// Ищет обычные файлы. Шаблон сопоставляется с путём от каталога поиска.
    /// Учитывает вложенные `.gitignore` и обходит каталоги в стабильном порядке.
    pub fn glob(&self, pattern: &str, options: SearchOptions) -> io::Result<SearchResult<PathBuf>> {
        let matcher = file_matcher(pattern)?;
        let mut walk = SearchWalk::new(self, &options.directory, Some(matcher))?;
        let mut result = SearchResult::new();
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

    /// Ищет совпадающие строки UTF-8, выдавая каждую строку контекста не более одного раза.
    /// Область поиска и правила исключения такие же, как у [`Workspace::glob`].
    /// Строки с NUL или некорректным UTF-8 пропускаются и прерывают контекст.
    pub fn grep(&self, pattern: &str, options: GrepOptions) -> io::Result<SearchResult<GrepLine>> {
        let escaped;
        let pattern = if options.literal {
            escaped = regex::escape(pattern);
            &escaped
        } else {
            pattern
        };
        let expression = RegexBuilder::new(pattern)
            .case_insensitive(options.case_insensitive)
            .build()
            .map_err(invalid_pattern)?;
        let include = options.include.as_deref().map(file_matcher).transpose()?;
        let limits = options.search.limits;
        let mut walk = SearchWalk::new(self, &options.search.directory, include)?;
        let mut result = SearchResult::new();
        let mut remaining_bytes = limits.max_bytes;
        while let Some(relative) = walk.next_file()? {
            let mut reader = self.open_file(&relative)?;
            let mut buffer = Vec::new();
            let mut preceding = VecDeque::<TextLine>::new();
            let mut buffered_bytes = 0;
            let mut omitted = false;
            let mut following = 0;
            let mut number = 0;
            let path_bytes = relative.as_os_str().len();
            while let Some(bytes) = read_search_line(&mut reader, &mut buffer)? {
                number += 1;
                let Ok(text) = text_line(bytes) else {
                    preceding.clear();
                    buffered_bytes = 0;
                    omitted = false;
                    following = 0;
                    continue;
                };
                let matching = expression.find(text);
                if matching.is_some() {
                    // Context is optional. Reserve room for the hit itself even
                    // when a large requested window or long lines exceed the page.
                    let reserve = path_bytes.saturating_add(text.len());
                    while buffered_bytes > remaining_bytes.saturating_sub(reserve) {
                        let Some(line) = preceding.pop_front() else {
                            break;
                        };
                        buffered_bytes -= path_bytes + line.text.len();
                        omitted = true;
                    }
                    result.truncated |= omitted;
                    omitted = false;
                    buffered_bytes = 0;
                    for context_line in preceding.drain(..) {
                        if !result.push_line(
                            &relative,
                            context_line,
                            false,
                            limits,
                            &mut remaining_bytes,
                        ) {
                            return Ok(result);
                        }
                    }
                    following = options.context;
                } else if following != 0 {
                    following -= 1;
                } else {
                    if options.context != 0 {
                        let line =
                            excerpt(number, text, remaining_bytes.saturating_sub(path_bytes), 0);
                        buffered_bytes += path_bytes + line.text.len();
                        preceding.push_back(line);
                        let capacity = limits.max_items.saturating_sub(result.items.len() + 1);
                        while preceding.len() > options.context.min(capacity)
                            || buffered_bytes > remaining_bytes
                        {
                            omitted = preceding.len() <= options.context;
                            let Some(line) = preceding.pop_front() else {
                                break;
                            };
                            buffered_bytes -= path_bytes + line.text.len();
                        }
                    }
                    continue;
                }
                let max_bytes = remaining_bytes.saturating_sub(path_bytes);
                let start = matching
                    .filter(|found| found.end() > max_bytes)
                    .map_or(0, |found| found.start());
                let line = excerpt(number, text, max_bytes, start);
                if !result.push_line(
                    &relative,
                    line,
                    matching.is_some(),
                    limits,
                    &mut remaining_bytes,
                ) {
                    return Ok(result);
                }
            }
        }
        Ok(result)
    }
}

// Регулярное выражение может найти совпадение за пределами выдаваемого фрагмента.
fn read_search_line<'a>(
    reader: &mut impl BufRead,
    buffer: &'a mut Vec<u8>,
) -> io::Result<Option<&'a [u8]>> {
    buffer.clear();
    if reader.read_until(b'\n', buffer)? == 0 {
        return Ok(None);
    }
    let bytes = buffer.as_slice();
    let line = bytes
        .strip_suffix(b"\n")
        .map_or(bytes, |line| line.strip_suffix(b"\r").unwrap_or(line));
    Ok(Some(line))
}

fn excerpt(number: usize, text: &str, max_bytes: usize, byte_offset: usize) -> TextLine {
    let end = byte_offset + max_bytes.min(text.len() - byte_offset);
    let end = text.floor_char_boundary(end);
    TextLine {
        number,
        text: text[byte_offset..end].to_owned(),
        byte_offset,
        truncated: byte_offset != 0 || end != text.len(),
    }
}

impl SearchResult<GrepLine> {
    fn push_line(
        &mut self,
        path: &Path,
        mut line: TextLine,
        matched: bool,
        limits: OutputLimits,
        remaining_bytes: &mut usize,
    ) -> bool {
        let path_bytes = path.as_os_str().len();
        if self.items.len() >= limits.max_items || path_bytes > *remaining_bytes {
            self.truncated = true;
            return false;
        }
        *remaining_bytes -= path_bytes;
        if line.text.len() > *remaining_bytes {
            line.text
                .truncate(line.text.floor_char_boundary(*remaining_bytes));
            line.truncated = true;
        }
        *remaining_bytes -= line.text.len();
        self.truncated |= line.truncated;
        self.items.push(GrepLine {
            path: path.to_path_buf(),
            line,
            matched,
        });
        true
    }
}

fn file_matcher(pattern: &str) -> io::Result<GlobMatcher> {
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
