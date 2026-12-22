use std::{num::NonZeroU32, sync::Arc};

use agentor_context::{CompactionError, CompactionPrefix, HistoryGroup};
use agentor_model::{AssistantMessage, Message};

use super::{Session, SessionError, context, turns};

/// Owned snapshot of a session's oldest completed turns for caller-supplied summarization.
pub struct CompactionCandidate {
    goal: Option<crate::GoalSnapshot>,
    revision: Arc<()>,
    previous_summary: Option<CompactionSnapshot>,
    prefix: CompactionPrefix,
}

impl CompactionCandidate {
    /// Original messages, grouped by turn in chronological order, after any previous summary.
    pub fn groups(&self) -> impl ExactSizeIterator<Item = &[Message]> + '_ {
        self.prefix.groups()
    }

    /// Earlier context already summarized when this automatic refresh was prepared.
    pub fn previous_summary(&self) -> Option<&CompactionSnapshot> {
        self.previous_summary.as_ref()
    }
}

/// Saved summary of the first `covered_turns` completed turns in the original history.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CompactionSnapshot {
    pub covered_turns: usize,
    /// Caller-supplied text without the model-request header.
    pub summary: String,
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
}

// The summary and journal carry older turns. Keep a short verbatim overlap so
// recent human corrections need not survive a model paraphrase to remain exact.
const VERBATIM_COVERED_TURNS: usize = 2;

pub(super) struct InstalledSummary {
    pub(super) snapshot: CompactionSnapshot,
    pub(super) covered_messages: usize,
    pub(super) verbatim_start: usize,
}

impl InstalledSummary {
    fn new(snapshot: CompactionSnapshot, prefix: &[HistoryGroup<'_>]) -> Self {
        Self {
            snapshot,
            covered_messages: covered_messages(prefix),
            verbatim_start: covered_messages(
                &prefix[..prefix.len().saturating_sub(VERBATIM_COVERED_TURNS)],
            ),
        }
    }

    pub(super) fn message(&self) -> Message {
        Message::Assistant(AssistantMessage {
            content: Some(format!(
                "Summary of earlier conversation:\n{}",
                self.snapshot.summary
            )),
            tool_calls: Vec::new(),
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
    /// Rejects blank text and a zero or out-of-range completed turn count. The caller must
    /// pair the snapshot with its original history prefix because the snapshot has no history ID.
    /// An active turn is excluded. Success invalidates outstanding candidates; failure leaves
    /// the previous summary and candidates unchanged. The conversation and pending tools are unchanged.
    /// The saved summary is accepted regardless of the current budget; model requests still
    /// enforce that budget when assembled.
    pub fn restore_compaction(&mut self, snapshot: CompactionSnapshot) -> Result<(), SessionError> {
        validate_summary(&snapshot.summary)?;
        if snapshot.covered_turns == 0 {
            return Err(CompactionError::EmptyPrefix.into());
        }
        let groups = self.completed_history_groups()?;
        let prefix = groups
            .get(..snapshot.covered_turns)
            .ok_or(CompactionError::TooFewGroups {
                required: snapshot.covered_turns,
                available: groups.len(),
            })?;
        self.publish_compaction(InstalledSummary::new(snapshot, prefix));
        Ok(())
    }

    /// Captures the first `count` completed turns of the original history, including any
    /// turns already summarized. An active turn is excluded even after its tool batch closes.
    /// Between turns, retained messages from an aborted turn are eligible too.
    /// Returns a compaction error if `count` is zero or larger than the completed history.
    pub fn prepare_compaction(&self, count: usize) -> Result<CompactionCandidate, SessionError> {
        let groups = self.completed_history_groups()?;
        Ok(CompactionCandidate {
            goal: self.goal().map(crate::Goal::snapshot),
            revision: Arc::clone(&self.compaction.revision),
            previous_summary: None,
            prefix: CompactionPrefix::capture(&groups, count)?,
        })
    }

    /// Prepares the completed prefix a model step would otherwise omit under its known
    /// budget, together with the model's window. A refresh includes the installed summary
    /// and only the newly omitted turns. Does not consult optional context sources or update
    /// the last request report. Requires a known window and a closed tool batch.
    pub fn prepare_automatic_compaction(
        &self,
    ) -> Result<Option<(CompactionCandidate, NonZeroU32)>, SessionError> {
        let Some(budget) = self.context_budget else {
            return Ok(None);
        };
        if self.abort_boundary.is_none() || !self.pending.is_empty() {
            return Ok(None);
        }
        let (_, report) = context::build_request_with_status(
            &self.request,
            self.goal(),
            Some(budget),
            self.compaction.summary.as_ref(),
            None,
            None,
            self.media_guidance_turn_start,
        )?;
        self.compaction_for_report(&report)
    }

    pub(super) fn compaction_for_report(
        &self,
        report: &super::ContextReport,
    ) -> Result<Option<(CompactionCandidate, NonZeroU32)>, SessionError> {
        let Some(window) = report
            .budget
            .and_then(|b| NonZeroU32::new(u32::try_from(b.window_tokens).ok()?))
        else {
            return Ok(None);
        };
        let covered = report.summarized_history_turns;
        let newly_omitted = report.omitted_history_turns - covered;
        if newly_omitted == 0 {
            return Ok(None);
        }
        Ok(Some((
            self.prepare_summary_extension(newly_omitted)?,
            window,
        )))
    }

    /// Capture the next completed turns after the installed summary, for incremental compaction.
    pub fn prepare_summary_extension(
        &self,
        count: usize,
    ) -> Result<CompactionCandidate, SessionError> {
        let groups = self.completed_history_groups()?;
        let covered = self
            .compaction
            .summary
            .as_ref()
            .map_or(0, |s| s.snapshot.covered_turns);
        Ok(CompactionCandidate {
            goal: self.goal().map(crate::Goal::snapshot),
            revision: Arc::clone(&self.compaction.revision),
            previous_summary: self.compaction_snapshot(),
            prefix: CompactionPrefix::capture(&groups[covered..], count)?,
        })
    }

    /// Estimate the next request between turns, without running context sources or
    /// recording a model step. A placeholder keeps the last completed turn optional.
    /// Returns the report and whether the selected messages require vision.
    pub fn preview_next_turn(
        &mut self,
        use_summary: bool,
    ) -> Result<(super::ContextReport, bool), SessionError> {
        self.history()?;
        self.push_message(
            Message::User {
                content: "Continue".into(),
            },
            None,
        );
        let result = context::build_request(
            &self.request,
            self.goal(),
            self.context_budget,
            if use_summary {
                self.compaction.summary.as_ref()
            } else {
                None
            },
            None,
        );
        self.request.messages.pop();
        self.continuations.pop();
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
    /// requires all completed turns after the new prefix to fit verbatim. It returns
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
        let groups = self.completed_history_groups()?;
        // The revision check binds a refresh to the installed summary that covered these turns.
        let already_covered = candidate
            .previous_summary()
            .map_or(0, |previous| previous.covered_turns);
        let verified = candidate
            .prefix
            .apply(&summary, &groups[already_covered..])?;
        let covered_turns = groups.len() - verified.tail.len();
        let retained_history = if candidate.previous_summary().is_some() {
            &groups[covered_turns..]
        } else {
            &[]
        };
        let proposed = InstalledSummary::new(
            CompactionSnapshot {
                covered_turns,
                summary,
            },
            &groups[..covered_turns],
        );
        if let Some(budget) = self.context_budget {
            let current = self.active_turn_messages();
            context::validate_compaction_budget(
                &self.request,
                self.goal(),
                budget,
                &proposed,
                current,
                retained_history,
            )?;
        }
        let installed = proposed.snapshot.clone();
        self.publish_compaction(proposed);
        Ok(installed)
    }

    fn publish_compaction(&mut self, summary: InstalledSummary) {
        agentor_diagnostics::info!(
            event = "compaction_installed",
            turns = summary.snapshot.covered_turns,
            messages = summary.covered_messages,
            bytes = summary.snapshot.summary.len()
        );
        self.compaction = CompactionState {
            revision: Arc::new(()),
            summary: Some(summary),
        };
    }

    fn completed_history_groups(&self) -> Result<Vec<HistoryGroup<'_>>, SessionError> {
        let messages = &self.request.messages;
        let completed = if self.abort_boundary.is_some() {
            &messages[..self.active_turn_start()]
        } else {
            messages
        };
        turns(completed)
            .map(|turn| HistoryGroup::new(turn, 0).map_err(SessionError::from))
            .collect()
    }
}

fn validate_summary(summary: &str) -> Result<(), SessionError> {
    if summary.trim().is_empty() {
        return Err(SessionError::EmptyCompactionSummary);
    }
    Ok(())
}

fn covered_messages(prefix: &[HistoryGroup<'_>]) -> usize {
    prefix.iter().map(|group| group.messages().len()).sum()
}
