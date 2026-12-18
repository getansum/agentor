//! Adapt only the unpublished replacement. Dropping the future discards all staged summaries.
use std::{error::Error, num::NonZeroU32, sync::Arc};

use agentor_core::{CompactionSnapshot, Session};
use agentor_model::ModelProvider;
use agentor_storage::{SessionEntry, SessionStore};

use super::{RuntimeError, SessionHandle};
use crate::compaction::{SummarizeError, summarize_switch};

type Result<T> = std::result::Result<T, Box<dyn Error>>;

#[cfg(test)]
mod tests;

fn window(session: &Session) -> Option<NonZeroU32> {
    NonZeroU32::new(session.context_window_tokens()?.try_into().ok()?)
}

impl SessionHandle {
    pub(crate) async fn adapt_model(&self, previous: &Self, vision: Option<bool>) -> Result<bool> {
        let (provider, model, limit) = previous.with_idle(|s| {
            Ok((
                Arc::clone(&s.provider),
                s.session.model().to_owned(),
                window(&s.session),
            ))
        })?;
        let mut guard = self
            .inner
            .state
            .try_lock()
            .map_err(|_| RuntimeError::Busy)?;
        let target = Self::idle_state(&mut guard)?;
        adapt(
            &mut target.session,
            target.provider.as_ref(),
            (provider.as_ref(), &model, limit),
            vision,
        )
        .await
    }

    pub(crate) fn commit_model(
        &self,
        changed: bool,
        store: &mut SessionStore,
        workspace: &str,
        entry: &mut SessionEntry,
    ) -> Result<()> {
        let mut guard = self
            .inner
            .state
            .try_lock()
            .map_err(|_| RuntimeError::Busy)?;
        let target = Self::idle_state(&mut guard)?;
        target
            .checkpoints
            .commit_model(&target.session, changed, store, workspace, entry)
    }
}

async fn adapt(
    session: &mut Session,
    target: &dyn ModelProvider,
    previous: (&dyn ModelProvider, &str, Option<NonZeroU32>),
    vision: Option<bool>,
) -> Result<bool> {
    let (source, model, old_window) = previous;
    let new_window = window(session);
    let mut covered = session.compaction_snapshot().map_or(0, |s| s.covered_turns);
    if covered > 0 && new_window > old_window {
        let (full, images) = session.preview_next_turn(false)?;
        if full.omitted_history_turns == 0 && (!images || vision != Some(false)) {
            session.clear_compaction();
            return Ok(true);
        }
    }
    let mut changed = false;
    let mut fallback = false;
    let mut batch = usize::MAX;
    loop {
        let (report, images) = session.preview_next_turn(true)?;
        let missing = report.omitted_history_turns - covered;
        if missing == 0 {
            if images && vision == Some(false) {
                return Err("The selected model cannot read images in this conversation".into());
            }
            return Ok(changed);
        }
        let mut count = missing.min(batch);
        let summary = loop {
            let candidate = session.prepare_summary_extension(count)?;
            let (provider, id, limit) = if fallback {
                (target, session.model(), new_window)
            } else {
                (source, model, old_window)
            };
            match summarize_switch(provider, id, &candidate, limit).await {
                Ok(text) => break text,
                Err(SummarizeError::HistoryTooLarge | SummarizeError::RequestOverBudget)
                    if count > 1 =>
                {
                    count = count.div_ceil(2);
                    batch = count;
                }
                Err(
                    SummarizeError::Provider(_)
                    | SummarizeError::RequestOverBudget
                    | SummarizeError::SummaryTooLarge,
                ) if !fallback => fallback = true,
                Err(error) => return Err(error.into()),
            }
        };
        covered += count;
        // Intermediate batches need not fit yet. Recheck the whole projection
        // after each summary, including its own cost, before allowing publication.
        session.restore_compaction(CompactionSnapshot {
            covered_turns: covered,
            summary,
        })?;
        changed = true;
    }
}
