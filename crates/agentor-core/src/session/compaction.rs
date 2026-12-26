use std::{num::NonZeroU32, sync::Arc};

use agentor_context::{CompactionError, CompactionPrefix, HistoryGroup, HistoryGroupError};
use agentor_model::{AssistantMessage, Message};

use super::{Session, SessionError, context, turns};

/// Owned snapshot of the oldest part of a session's history for caller-supplied
/// summarization: completed turns and possibly the first steps of the active turn.
pub struct CompactionCandidate {
    goal: Option<crate::GoalSnapshot>,
    revision: Arc<()>,
    previous_summary: Option<CompactionSnapshot>,
    prefix: CompactionPrefix,
    /// Messages of the full history the summary will cover, earlier summary included.
    covered_messages: usize,
}

impl CompactionCandidate {
    /// Original messages, grouped by turn in chronological order, after any previous summary.
    pub fn groups(&self) -> impl ExactSizeIterator<Item = &[Message]> + '_ {
        self.prefix.groups()
    }

    /// Messages of the full history the new summary will cover, including those of
    /// [`Self::previous_summary`].
    pub fn covered_messages(&self) -> usize {
        self.covered_messages
    }

    /// Earlier context already summarized when this automatic refresh was prepared.
    pub fn previous_summary(&self) -> Option<&CompactionSnapshot> {
        self.previous_summary.as_ref()
    }
}

/// Saved summary of the beginning of the original history.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CompactionSnapshot {
    /// Covered messages from the start of the history. The boundary may fall inside a
    /// turn, but never between a tool call and its results.
    pub covered_messages: usize,
    /// Caller-supplied text without the model-request header.
    pub summary: String,
}

/// An automatic summary that was not installed. Another one is worth its price only
/// after the conversation has grown.
#[derive(Clone, Copy)]
pub(super) struct FailedCompaction {
    history: usize,
    cost: u64,
    /// The summary was generated but did not fit. A new turn does not change that.
    rejected: bool,
}

/// Result of removing the installed summary from a session.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CompactionClearOutcome {
    Cleared,
    NoSummary,
}

#[derive(Default)]
pub(super) struct CompactionState {
    // Allocation identity distinguishes sessions and compaction revisions, even
    // when their message contents are identical. Candidates keep the allocation alive.
    revision: Arc<()>,
    pub(super) summary: Option<InstalledSummary>,
    failed: Option<FailedCompaction>,
}

// The summary and journal carry older turns. Keep a short verbatim overlap so
// recent human corrections need not survive a model paraphrase to remain exact.
const VERBATIM_COVERED_TURNS: usize = 2;

const INSIDE_TURN_NOTE: &str = "\n\nThe last request covered here was still in progress. Its completed steps are recorded only in this summary; do not repeat them.";

pub(super) struct InstalledSummary {
    pub(super) snapshot: CompactionSnapshot,
    pub(super) covered_messages: usize,
    /// Whole turns among the covered messages.
    pub(super) covered_turns: usize,
    pub(super) verbatim_start: usize,
    /// The coverage ended inside a turn when the summary was installed.
    inside_turn: bool,
}

impl InstalledSummary {
    /// `history` is the full history, at least as long as the covered prefix.
    fn new(snapshot: CompactionSnapshot, history: &[Message]) -> Self {
        let covered_messages = snapshot.covered_messages;
        let mut start = 0;
        let starts: Vec<_> = turns(&history[..covered_messages])
            .map(|turn| {
                let first = start;
                start += turn.len();
                first
            })
            .collect();
        let inside_turn = history
            .get(covered_messages)
            .is_some_and(|next| !matches!(next, Message::User { .. } | Message::UserMedia { .. }));
        Self {
            covered_turns: starts.len() - usize::from(inside_turn),
            verbatim_start: starts
                .get(starts.len().saturating_sub(VERBATIM_COVERED_TURNS))
                .copied()
                .unwrap_or_default(),
            snapshot,
            covered_messages,
            inside_turn,
        }
    }

    pub(super) fn message(&self) -> Message {
        Message::Assistant(AssistantMessage {
            content: Some(format!(
                "Summary of earlier conversation:\n{}{}",
                self.snapshot.summary,
                if self.inside_turn {
                    INSIDE_TURN_NOTE
                } else {
                    ""
                }
            )),
            tool_calls: Vec::new(),
            continuation: None,
        })
    }
}

impl Session {
    /// Copies the installed summary for saving alongside the original history or question checkpoint.
    pub fn compaction_snapshot(&self) -> Option<CompactionSnapshot> {
        self.compaction
            .summary
            .as_ref()
            .map(|summary| summary.snapshot.clone())
    }

    /// Removes the installed summary and invalidates outstanding compaction candidates.
    /// Subsequent requests select context from the original history under the usual budget.
    /// The conversation, active turn, pending tools, goal and last context report are unchanged.
    /// If no summary is installed, the history representation does not change, so outstanding
    /// candidates remain valid and this returns [`CompactionClearOutcome::NoSummary`].
    pub fn clear_compaction(&mut self) -> CompactionClearOutcome {
        if self.compaction.summary.is_none() {
            return CompactionClearOutcome::NoSummary;
        }
        self.compaction = CompactionState::default();
        CompactionClearOutcome::Cleared
    }

    /// Reinstalls a saved summary after [`Self::restore_history`] or [`Self::restore_at_question`].
    /// Rejects blank text, an empty or out-of-range prefix, and one that separates a
    /// tool call from its results. The caller must pair the snapshot with its original
    /// history because the snapshot has no history ID. An unfinished tool batch cannot be
    /// covered. Success invalidates outstanding candidates; failure leaves the previous
    /// summary and candidates unchanged. The conversation and pending tools are unchanged.
    /// The saved summary is accepted regardless of the current budget; model requests still
    /// enforce that budget when assembled.
    pub fn restore_compaction(&mut self, snapshot: CompactionSnapshot) -> Result<(), SessionError> {
        validate_summary(&snapshot.summary)?;
        let covered = snapshot.covered_messages;
        if covered == 0 {
            return Err(CompactionError::EmptyPrefix.into());
        }
        let closed = self.closed_messages();
        let prefix = closed
            .get(..covered)
            .ok_or(CompactionError::BeyondHistory {
                messages: covered,
                available: closed.len(),
            })?;
        HistoryGroup::new(prefix, 0)?;
        let summary = InstalledSummary::new(snapshot, &self.request.messages);
        self.publish_compaction(summary);
        Ok(())
    }

    /// Captures the first `count` completed turns of the original history, including any
    /// turns already summarized. An active turn is excluded even after its tool batch closes.
    /// Between turns, retained messages from an aborted turn are eligible too.
    /// Returns a compaction error if `count` is zero or larger than the completed history.
    pub fn prepare_compaction(&self, count: usize) -> Result<CompactionCandidate, SessionError> {
        self.capture_turns(0, count, None)
    }

    /// Prepares a summary once the input exceeds the compaction threshold of the context
    /// policy, together with the model's window. Covers the completed turns, then the
    /// closed steps of the active turn, needed to bring the input down to the target. A
    /// refresh includes the installed summary and only the newly covered messages. Does
    /// not consult optional context sources or update the last request report. Requires a
    /// known window and a closed tool batch.
    pub fn prepare_automatic_compaction(
        &self,
    ) -> Result<Option<(CompactionCandidate, NonZeroU32)>, SessionError> {
        let Some(budget) = self.input_budget() else {
            return Ok(None);
        };
        if self.abort_boundary.is_none() || !self.pending.is_empty() {
            return Ok(None);
        }
        let replay = self.replayed_tokens();
        let source = self.request_source(&replay, self.compaction.summary.as_ref());
        let Some(point) = context::compaction_point(&source, &self.reduction)? else {
            return Ok(None);
        };
        self.candidate_at(point, budget.window)
    }

    /// `window` is the room the summary request itself has.
    pub(super) fn candidate_at(
        &self,
        point: context::CompactionPoint,
        window: u64,
    ) -> Result<Option<(CompactionCandidate, NonZeroU32)>, SessionError> {
        let Some(window) = u32::try_from(window).ok().and_then(NonZeroU32::new) else {
            return Ok(None);
        };
        let start = self.covered_messages();
        let groups = history_groups(&self.request.messages[start..point.end])?;
        let candidate = self.capture(start, &groups, groups.len(), self.compaction_snapshot())?;
        Ok(Some((candidate, window)))
    }

    /// Whether an automatic summary at `point` may be requested after earlier failures.
    /// `blocked` means the request cannot be sent without it.
    pub(super) fn compaction_due(&self, point: context::CompactionPoint, blocked: bool) -> bool {
        self.compaction.failed.is_none_or(|failed| {
            failed.history != self.request.messages.len()
                && (blocked || point.cost >= failed.cost + point.available / 8)
        })
    }

    pub(super) fn compaction_failed(&mut self, point: context::CompactionPoint, rejected: bool) {
        self.compaction.failed = Some(FailedCompaction {
            history: self.request.messages.len(),
            cost: point.cost,
            rejected,
        });
    }

    pub(super) fn has_failed_compaction(&self) -> bool {
        self.compaction.failed.is_some()
    }

    /// A provider failure may be over by the next turn.
    pub(super) fn retry_failed_compaction(&mut self) {
        self.compaction.failed = self.compaction.failed.filter(|failed| failed.rejected);
    }

    /// Capture older completed turns after the installed summary, retaining the
    /// latest completed turn verbatim. Return `None` when there is no new prefix.
    pub fn prepare_recent_compaction(&self) -> Result<Option<CompactionCandidate>, SessionError> {
        let start = self.covered_messages();
        let completed = self.completed_history_end();
        let groups = history_groups(
            self.request
                .messages
                .get(start..completed)
                .unwrap_or_default(),
        )?;
        let count = groups.len().saturating_sub(1);
        if count == 0 {
            return Ok(None);
        }
        self.capture(start, &groups, count, self.compaction_snapshot())
            .map(Some)
    }

    fn completed_history_end(&self) -> usize {
        if self.abort_boundary.is_some() {
            self.active_turn_start()
        } else {
            self.request.messages.len()
        }
    }

    /// Capture the next completed turns after the installed summary, for incremental compaction.
    pub fn prepare_summary_extension(
        &self,
        count: usize,
    ) -> Result<CompactionCandidate, SessionError> {
        self.capture_turns(self.covered_messages(), count, self.compaction_snapshot())
    }

    pub(super) fn covered_messages(&self) -> usize {
        self.compaction
            .summary
            .as_ref()
            .map_or(0, |summary| summary.covered_messages)
    }

    /// Captures the first `count` completed turns from `start` on. A turn the coverage
    /// ended in counts with its remaining messages.
    fn capture_turns(
        &self,
        start: usize,
        count: usize,
        previous_summary: Option<CompactionSnapshot>,
    ) -> Result<CompactionCandidate, SessionError> {
        let messages = &self.request.messages;
        let groups = history_groups(
            messages
                .get(start..self.completed_history_end())
                .unwrap_or_default(),
        )?;
        self.capture(start, &groups, count, previous_summary)
    }

    fn capture(
        &self,
        start: usize,
        groups: &[HistoryGroup<'_>],
        count: usize,
        previous_summary: Option<CompactionSnapshot>,
    ) -> Result<CompactionCandidate, SessionError> {
        let prefix = CompactionPrefix::capture(groups, count)?;
        Ok(CompactionCandidate {
            goal: self.goal().map(crate::Goal::snapshot),
            revision: Arc::clone(&self.compaction.revision),
            previous_summary,
            covered_messages: start + prefix.groups().map(<[Message]>::len).sum::<usize>(),
            prefix,
        })
    }

    /// The configured request without the transient parts a step adds to it.
    fn request_source<'a>(
        &'a self,
        replay: &'a [u64],
        summary: Option<&'a InstalledSummary>,
    ) -> context::Source<'a> {
        context::Source {
            full: &self.request,
            goal: self.goal(),
            budget: self.input_budget(),
            policy: self.context_policy,
            summary,
            notes: &[],
            late_goal: false,
            pins: &self.pins,
            // Between turns there is no required turn after the history.
            turn_start: Some(if self.abort_boundary.is_some() {
                self.active_turn_start()
            } else {
                self.request.messages.len()
            }),
            replay,
        }
    }

    /// Estimate the next request between turns, without running context sources or
    /// recording a model step. A placeholder keeps the last completed turn optional.
    /// Returns the report and whether the selected messages require vision.
    pub fn preview_next_turn(
        &mut self,
        use_summary: bool,
    ) -> Result<(super::ContextReport, bool), SessionError> {
        self.history()?;
        self.request.messages.push(Message::User {
            content: "Continue".into(),
        });
        let replay = self.replayed_tokens();
        let summary = self.compaction.summary.as_ref().filter(|_| use_summary);
        let source = context::Source {
            turn_start: None,
            ..self.request_source(&replay, summary)
        };
        let result = context::build_projected_request(&source, &mut self.reduction.clone());
        self.request.messages.pop();
        let (request, report) = result?;
        Ok((
            report,
            request.messages.iter().any(|m| !m.image_refs().is_empty()),
        ))
    }

    /// Installs a nonblank summary of `candidate` in subsequent model requests.
    /// Appending turns does not invalidate the candidate; a goal change does. A successful
    /// restore, summary installation or summary removal invalidates all outstanding candidates.
    /// A failure leaves the existing summary and history unchanged.
    ///
    /// The summary replaces the verified prefix in the request. To save it alongside the
    /// original history, use [`Self::compaction_snapshot`].
    /// With a known budget, this checks the estimated size of the required request with the
    /// proposed summary and the active turn, if any. For an automatic refresh it also
    /// requires all completed turns after the new prefix to fit. Old tool results count in
    /// the reduced form requests would show. It returns
    /// [`SessionError::CompactionSummaryTooLarge`] if that context does not fit. The check
    /// does not reserve room for a future user message or tool result. [`Self::step`] still
    /// enforces the budget on each request and selects which remaining completed turns to send.
    /// The caller supplies the entire summary for this prefix; the session does not generate or merge it.
    pub fn install_compaction(
        &mut self,
        candidate: CompactionCandidate,
        summary: String,
    ) -> Result<CompactionSnapshot, SessionError> {
        if !Arc::ptr_eq(&self.compaction.revision, &candidate.revision)
            || candidate.goal != self.goal().map(crate::Goal::snapshot)
        {
            return Err(SessionError::StaleCompactionCandidate);
        }
        validate_summary(&summary)?;
        // The revision check binds a refresh to the installed summary it starts after.
        let start = candidate
            .previous_summary()
            .map_or(0, |previous| previous.covered_messages);
        let covered_messages = candidate.covered_messages;
        let closed = self.closed_messages();
        let captured =
            closed
                .get(start..covered_messages)
                .ok_or(CompactionError::BeyondHistory {
                    messages: covered_messages,
                    available: closed.len(),
                })?;
        candidate
            .prefix
            .apply(&summary, &history_groups(captured)?)?;
        let proposed = InstalledSummary::new(
            CompactionSnapshot {
                covered_messages,
                summary,
            },
            &self.request.messages,
        );
        let replay = self.replayed_tokens();
        context::validate_compaction(
            &self.request_source(&replay, Some(&proposed)),
            &self.reduction,
            candidate.previous_summary().is_some(),
        )?;
        let installed = proposed.snapshot.clone();
        self.publish_compaction(proposed);
        Ok(installed)
    }

    fn publish_compaction(&mut self, summary: InstalledSummary) {
        agentor_diagnostics::info!(
            event = "compaction_installed",
            turns = summary.covered_turns,
            messages = summary.covered_messages,
            bytes = summary.snapshot.summary.len()
        );
        self.compaction = CompactionState {
            revision: Arc::new(()),
            summary: Some(summary),
            failed: None,
        };
    }

    /// The history without a tool batch that still waits for results.
    fn closed_messages(&self) -> &[Message] {
        let messages = &self.request.messages;
        &messages[..self.abort_boundary.unwrap_or(messages.len())]
    }
}

fn history_groups(messages: &[Message]) -> Result<Vec<HistoryGroup<'_>>, HistoryGroupError> {
    turns(messages)
        .map(|turn| HistoryGroup::new(turn, 0))
        .collect()
}

fn validate_summary(summary: &str) -> Result<(), SessionError> {
    if summary.trim().is_empty() {
        return Err(SessionError::EmptyCompactionSummary);
    }
    Ok(())
}
