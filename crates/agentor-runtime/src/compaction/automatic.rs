use agentor_core::Session;
use agentor_model::{CancellationToken, ModelProvider};

use super::{GenerateCompactionError, install_generated};

/// Attempts one tool-free summary at a model step boundary.
/// Returns `true` only if it installed a summary. A pre-cancelled token, a model with
/// no configured window, or no newly omitted history skips generation. A refresh
/// uses the installed summary and the newly omitted turns.
/// Errors leave the session unchanged. The caller owns persistence and may fall back
/// to the regular request on failure unless the turn was cancelled.
pub async fn maybe_generate_and_install(
    session: &mut Session,
    provider: &dyn ModelProvider,
    cancellation: &CancellationToken,
) -> Result<bool, GenerateCompactionError> {
    if cancellation.is_cancelled() {
        return Ok(false);
    }
    let Some((candidate, window)) = session.prepare_automatic_compaction()? else {
        return Ok(false);
    };
    install_generated(session, candidate, provider, Some(window), cancellation).await?;
    Ok(true)
}

pub(crate) fn before_model<'a>(
    provider: &'a dyn ModelProvider,
    model: &'a str,
    candidate: &'a agentor_core::CompactionCandidate,
    window: std::num::NonZeroU32,
    cancellation: &'a CancellationToken,
) -> futures_util::future::BoxFuture<'a, Option<String>> {
    Box::pin(async move {
        super::request_summary(provider, model, candidate, Some(window), cancellation)
            .await
            .inspect_err(|error| {
                use super::{CompactionRequestError::Summary, SummarizeError::*};
                let reason = match error {
                    Summary(Cancelled) => "cancelled",
                    Summary(HistoryTooLarge | RequestOverBudget) => "budget",
                    Summary(EncodeHistory) => "encoding",
                    Summary(Provider(_)) => "provider",
                    Summary(
                        SummaryTooLarge
                        | ToolCall
                        | IncompleteResponse
                        | UnsuccessfulFinish(_)
                        | EmptySummary,
                    ) => "invalid_response",
                };
                agentor_diagnostics::debug!(event = "summary_unavailable", reason);
            })
            .ok()
    })
}

#[cfg(test)]
#[path = "automatic_tests.rs"]
mod tests;
