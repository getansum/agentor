use crate::mutation::MutationError;

/// Буквальная замена UTF-8. Поиск ведётся в исходных байтах, включая переводы строк.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Replacement<'a> {
    pub old: &'a str,
    pub new: &'a str,
}

pub(crate) fn apply(original: &str, changes: &[Replacement<'_>]) -> Result<String, MutationError> {
    let mut planned = Vec::with_capacity(changes.len());
    for (index, change) in changes.iter().enumerate() {
        if change.old.is_empty() {
            agentor_diagnostics::warn!(
                event = "edit_replacement_rejected",
                reason = "empty_match",
                replacement_index = index
            );
            return Err(MutationError::EmptyMatch { index });
        }
        let Some(start) = original.find(change.old) else {
            agentor_diagnostics::warn!(
                event = "edit_replacement_rejected",
                reason = "match_not_found",
                replacement_index = index,
                old_bytes = change.old.len(),
                new_bytes = change.new.len(),
                snapshot_bytes = original.len(),
                old_crlf = change.old.matches("\r\n").count(),
                old_lf = change.old.matches('\n').count(),
                snapshot_crlf = original.matches("\r\n").count(),
                snapshot_lf = original.matches('\n').count()
            );
            return Err(MutationError::MatchNotFound { index });
        };
        // Начинаем со следующего символа, чтобы обнаружить и перекрывающиеся совпадения.
        let next = original.ceil_char_boundary(start + 1);
        if let Some(offset) = original[next..].find(change.old) {
            agentor_diagnostics::warn!(
                event = "edit_replacement_rejected",
                reason = "ambiguous_match",
                replacement_index = index,
                first_line = line_at(original, start),
                second_line = line_at(original, next + offset)
            );
            return Err(MutationError::AmbiguousMatch {
                index,
                lines: [line_at(original, start), line_at(original, next + offset)],
            });
        }
        planned.push((start, start + change.old.len(), index, change.new));
    }

    planned.sort_unstable_by_key(|&(start, _, index, _)| (start, index));
    let mut result = String::with_capacity(original.len());
    let mut cursor = 0;
    for (start, end, index, new) in planned {
        if start < cursor {
            agentor_diagnostics::warn!(
                event = "edit_replacement_rejected",
                reason = "overlapping_match",
                replacement_index = index
            );
            return Err(MutationError::OverlappingMatch { index });
        }
        result.push_str(&original[cursor..start]);
        result.push_str(new);
        cursor = end;
    }
    result.push_str(&original[cursor..]);
    Ok(result)
}

fn line_at(text: &str, offset: usize) -> usize {
    text.as_bytes()[..offset]
        .iter()
        .filter(|&&byte| byte == b'\n')
        .count()
        + 1
}
