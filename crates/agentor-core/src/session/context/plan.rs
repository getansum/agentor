//! Decide how much of the history a summary should replace.
use agentor_model::Message;

use super::{Source, input::Reduction, retain_mission, turns};
use crate::SessionError;

/// Room kept for the summary itself, at most.
const SUMMARY_TOKENS: u64 = 2048;

/// The prefix of the full history a new summary should cover.
#[derive(Clone, Copy, Debug)]
pub(in crate::session) struct CompactionPoint {
    /// Messages of the full history, including any already summarized.
    pub end: usize,
    /// Estimated input before the compaction, had nothing been omitted.
    pub cost: u64,
    pub available: u64,
}

/// Returns the shortest prefix whose summary brings the input down to `compact_to`,
/// once the input exceeds `compact_at`. Whole completed turns go first, then the closed
/// tool batches of the active turn. Its latest batch stays: the model has not seen the
/// results yet. `None` means there is nothing to summarize, or too little to pay for
/// a summary and an uncached request.
pub(in crate::session) fn compaction_point(
    source: &Source<'_>,
    reduction: &Reduction,
) -> Result<Option<CompactionPoint>, SessionError> {
    let Some(budget) = source.budget else {
        return Ok(None);
    };
    let available = budget.available_input()?;
    let projection = source.project(available, &mut reduction.clone())?;
    let cost = projection.cost;
    if cost <= share(available, source.policy.compact_at) {
        return Ok(None);
    }
    let target = share(available, source.policy.compact_to);
    let reserve = (available / 16).min(SUMMARY_TOKENS);
    let covered = source.covered();
    let mut freed = 0;
    let mut start = 0;
    for end in boundaries(&projection.messages, projection.active) {
        let segment = &projection.messages[start..end];
        freed +=
            projection.counter.messages(segment)? + source.replayed(covered + start..covered + end);
        if start >= projection.active {
            let mut mission = Vec::new();
            retain_mission(&mut mission, segment);
            freed = freed.saturating_sub(projection.counter.messages(&mission)?);
        }
        start = end;
        if (cost + reserve).saturating_sub(freed) <= target {
            break;
        }
    }
    let gain = freed.saturating_sub(reserve);
    // Below the limit nothing is lost by waiting for a larger piece.
    let worthwhile = if cost > available {
        freed > 0
    } else {
        gain >= available / 10
    };
    Ok(worthwhile.then_some(CompactionPoint {
        end: covered + start,
        cost,
        available,
    }))
}

/// Positions where the history can be cut without separating a call from its results.
fn boundaries(messages: &[Message], active: usize) -> Vec<usize> {
    let (history, current) = messages.split_at(active);
    let mut end = 0;
    let mut ends: Vec<_> = turns(history)
        .map(|turn| {
            end += turn.len();
            end
        })
        .collect();
    ends.extend(
        current
            .iter()
            .enumerate()
            .skip(1)
            .filter(|(_, message)| matches!(message, Message::Assistant(_)))
            .map(|(index, _)| active + index),
    );
    ends
}

pub(in crate::session) fn share(available: u64, percent: u8) -> u64 {
    available.saturating_mul(u64::from(percent)) / 100
}
