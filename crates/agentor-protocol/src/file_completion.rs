//! Shared matching for project-file suggestions. No filesystem access.
use std::{cmp::Reverse, ops::Range};

use nucleo_matcher::{
    Matcher, Utf32Str,
    pattern::{AtomKind, CaseMatching, Normalization, Pattern},
};

/// The unfinished `@` token at a byte cursor; email addresses are not mentions.
pub fn query(text: &str, cursor: usize) -> Option<(Range<usize>, &str)> {
    let prefix = text.get(..cursor)?;
    if prefix.trim_start().starts_with('/') {
        return None;
    }
    let start = prefix
        .trim_end_matches(|ch: char| !ch.is_whitespace())
        .len();
    let query = prefix[start..].strip_prefix('@')?;
    if query.starts_with('"') {
        return None;
    }
    let suffix = text.get(cursor..)?;
    let end = cursor + suffix.find(char::is_whitespace).unwrap_or(suffix.len());
    Some((start..end, query))
}

/// Prefer literal matches, then rank approximate matches with the TUI's fuzzy matcher.
pub fn matches(files: &[String], query: &str) -> Vec<String> {
    let query = query.to_lowercase();
    let pattern = Pattern::new(
        &query,
        CaseMatching::Ignore,
        Normalization::Never,
        AtomKind::Fuzzy,
    );
    let mut matcher = Matcher::new(nucleo_matcher::Config::DEFAULT);
    let mut buffer = Vec::new();
    let mut matches: Vec<_> = files
        .iter()
        .filter_map(|path| {
            let lower = path.to_lowercase();
            let name = lower.rsplit(['/', '\\']).next().unwrap_or(&lower);
            let rank = if name.starts_with(&query) {
                0
            } else if lower.starts_with(&query) {
                1
            } else if lower.contains(&query) {
                2
            } else {
                3
            };
            let score = if rank == 3 {
                pattern.score(Utf32Str::new(path, &mut buffer), &mut matcher)?
            } else {
                0
            };
            Some((rank, Reverse(score), path))
        })
        .collect();
    matches.sort_unstable();
    matches
        .into_iter()
        .take(8)
        .map(|(_, _, path)| path.clone())
        .collect()
}
