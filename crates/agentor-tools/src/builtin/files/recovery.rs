//! Recovery metadata must come from the authorized directory view or the
//! captured base, never a second read of the live file.
use super::*;

#[derive(Debug, thiserror::Error)]
#[error("{source}")]
pub(super) struct Details {
    source: Box<dyn Error>,
    extra: Value,
}

impl Details {
    pub(super) fn output(&self, name: &str, path: Option<&str>) -> Option<Value> {
        let mut data = file_error(name, path, self.source.as_ref())?;
        for (key, value) in self.extra.as_object()? {
            data[key] = value.clone();
        }
        Some(data)
    }
}

pub(super) fn missing(workspace: &Workspace, path: &str, error: Box<dyn Error>) -> Box<dyn Error> {
    let io = match error.downcast_ref::<MutationError>() {
        Some(MutationError::Io(e)) => Some(e),
        _ => error.downcast_ref::<io::Error>(),
    };
    if !io.is_some_and(|e| e.kind() == io::ErrorKind::NotFound) {
        return error;
    }
    let path = Path::new(path);
    let (Some(parent), Some(name)) = (path.parent(), path.file_name().and_then(|n| n.to_str()))
    else {
        return error;
    };
    let directory = if parent.as_os_str().is_empty() {
        Path::new(".")
    } else {
        parent
    };
    let Ok(Some(page)) = workspace.read_directory(directory, None) else {
        return error;
    };
    // Prefer siblings with a common prefix; bound both work and output.
    let mut candidates = page.entries;
    candidates.sort_by_cached_key(|(candidate, _)| {
        std::cmp::Reverse(
            candidate
                .chars()
                .zip(name.chars())
                .take_while(|(a, b)| a.eq_ignore_ascii_case(b))
                .count(),
        )
    });
    let suggestions: Vec<_> = candidates
        .into_iter()
        .filter(|(_, kind)| {
            matches!(
                kind,
                DirectoryEntryKind::File | DirectoryEntryKind::Directory
            )
        })
        .map(|(name, _)| parent.join(name))
        .filter(|p| p.as_os_str().len() <= 512)
        .take(3)
        .collect();
    Box::new(Details {
        source: error,
        extra: json!({"suggestions":suggestions,"next_call":{"name":"read","arguments":{"path":directory}}}),
    })
}

/// Largest file searched for a fragment close to the rejected one.
const NEAREST_BYTES: usize = 1024 * 1024;

/// Explains a rejected replacement against the captured base the model matched.
/// `changes` are the exact replacements the error counts; a labeled edit has none.
pub(super) fn replacement(
    base: &mut EditFile,
    error: MutationError,
    changes: &[Change],
) -> Box<dyn Error> {
    use MutationError::*;
    let (index, reason, hint) = match &error {
        EmptyMatch { index } => (*index, "empty_match", "Use a non-empty old fragment."),
        MatchNotFound { index } => (
            *index,
            "match_not_found",
            "Check exact spelling, line endings and at_line against the current file.",
        ),
        OverlappingMatch { index } => (
            *index,
            "overlapping_match",
            "Combine overlapping replacements into a single change.",
        ),
        AmbiguousMatch { index, .. } => (
            *index,
            "ambiguous_match",
            "Include more surrounding text or use at_line if the match is unique on that line.",
        ),
        _ => return error.into(),
    };
    let mut extra = json!({"replacement_index": index, "field":format!("changes[{index}]"), "reason":reason, "hint":hint,"code":"invalid_replacement"});
    if let AmbiguousMatch { lines, .. } = &error {
        let mut context = Vec::new();
        for &number in lines {
            if let Ok(page) = base.page(number, number, 0, 1, 256)
                && let Some(line) = page.lines.first()
                && !line.truncated
            {
                context.push(json!({"line":number,"text":line.text}));
            }
            if lines[0] == lines[1] {
                break;
            }
        }
        extra["lines"] = json!(lines);
        extra["context"] = json!(context);
    }
    if let MatchNotFound { index } = &error
        && let Some(change) = changes.get(*index)
        && let Ok(text) = base.load_for_merge(NEAREST_BYTES)
        && let Some(nearest) = nearest::candidate(
            text.text(),
            &change.old,
            change.at_line.map(std::num::NonZeroUsize::get),
        )
    {
        extra["nearest"] = nearest;
        extra["hint"] = json!(
            "nearest shows the closest text in the current file and the line it starts at. Copy old from it exactly and correct at_line if used, or read the file if this is not the intended place."
        );
    }
    Box::new(Details {
        source: error.into(),
        extra,
    })
}

pub(super) fn patch(
    path: &str,
    origins: &[(usize, usize)],
    error: Box<dyn Error>,
) -> Box<dyn Error> {
    let mut details = error.downcast::<Details>().unwrap_or_else(|source| {
        Box::new(Details {
            source,
            extra: json!({}),
        })
    });
    let mut file = origins[0].0;
    if let Some(index) = details.extra["replacement_index"].as_u64() {
        let (original, change) = origins[index as usize];
        file = original;
        details.extra["replacement_index"] = json!(change);
        details.extra["field"] = json!(format!("files[{file}].changes[{change}]"));
        // The underlying message uses the grouped index, not the request index.
        details.extra["error"] = json!(format!(
            "files[{file}].changes[{change}]: {}",
            details.extra["reason"].as_str().unwrap_or_default()
        ));
    }
    details.extra["file_index"] = json!(file);
    details.extra["path"] = json!(path);
    details
}
