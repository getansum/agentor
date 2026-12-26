//! Generate and install conversation summaries with a caller-owned session.

use std::num::{NonZeroU32, NonZeroUsize};

use agentor_core::{CompactionCandidate, Session, SessionError};
use agentor_model::{CancellationToken, ModelProvider};
use thiserror::Error;

mod automatic;
mod background;
mod summarize;

pub(crate) use automatic::before_model;
pub use automatic::maybe_generate_and_install;
pub use background::{
    CompactionInstallError, CompactionResult, CompactionStartError, CompactionTaskHandle,
    CompactionTasks,
};
pub use summarize::SummarizeError;
pub(crate) use summarize::summarize_switch;

#[derive(Debug, Error)]
pub enum CompactionRequestError {
    #[error(transparent)]
    Summary(#[from] SummarizeError),
}

#[derive(Debug, Error)]
pub enum GenerateCompactionError {
    #[error(transparent)]
    Session(#[from] SessionError),
    #[error(transparent)]
    Request(#[from] CompactionRequestError),
}

/// Installs a summary of the specified prefix of completed turns.
/// On rejection, the existing history and summary are unchanged.
pub fn install_summary(
    session: &mut Session,
    count: NonZeroUsize,
    summary: String,
) -> Result<agentor_core::CompactionSnapshot, SessionError> {
    let candidate = session.prepare_compaction(count.get())?;
    session.install_compaction(candidate, summary)
}

/// Generates a tool-free summary of the specified prefix and installs it on success.
/// A rejected or cancelled request leaves the session unchanged.
pub async fn generate_and_install(
    session: &mut Session,
    count: NonZeroUsize,
    provider: &dyn ModelProvider,
    cancellation: &CancellationToken,
) -> Result<(), GenerateCompactionError> {
    let candidate = session.prepare_compaction(count.get())?;
    let window = session.model_context_window();
    install_generated(session, candidate, provider, window, cancellation).await
}

pub(crate) async fn compact_recent(
    session: &mut Session,
    provider: &dyn ModelProvider,
) -> Result<bool, GenerateCompactionError> {
    let Some(candidate) = session.prepare_recent_compaction()? else {
        return Ok(false);
    };
    let window = session.model_context_window();
    install_generated(
        session,
        candidate,
        provider,
        window,
        &CancellationToken::new(),
    )
    .await?;
    Ok(true)
}

async fn install_generated(
    session: &mut Session,
    candidate: CompactionCandidate,
    provider: &dyn ModelProvider,
    window: Option<NonZeroU32>,
    cancellation: &CancellationToken,
) -> Result<(), GenerateCompactionError> {
    let text = request_summary(provider, session.model(), &candidate, window, cancellation).await?;
    if cancellation.is_cancelled() {
        return Err(CompactionRequestError::Summary(SummarizeError::Cancelled).into());
    }
    session.install_compaction(candidate, text)?;
    Ok(())
}

async fn request_summary(
    provider: &dyn ModelProvider,
    model: &str,
    candidate: &CompactionCandidate,
    window: Option<NonZeroU32>,
    cancellation: &CancellationToken,
) -> Result<String, CompactionRequestError> {
    summarize::summarize(provider, model, candidate, window, cancellation.clone())
        .await
        .map_err(CompactionRequestError::from)
}
