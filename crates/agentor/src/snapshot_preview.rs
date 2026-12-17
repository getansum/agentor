use std::{fmt, path::Path};

use agentor_runtime::{SnapshotPath, snapshot_preview as service};

pub(crate) use service::{
    SnapshotTransferMode, check_publication, check_startup_publication,
    history::{SnapshotApplyWithHistoryError, apply_configured},
};

/// CLI display of pending changes in snapshot path order.
#[derive(Debug)]
pub(crate) struct SnapshotPreview(service::SnapshotPreview);

impl fmt::Display for SnapshotPreview {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.0.changes().is_empty() {
            return f.write_str("Snapshot transfer: no pending changes");
        }

        f.write_str("Snapshot transfer:")?;
        for (path, kind) in self.0.changes() {
            write!(f, "\n  {kind:?} {:?}", path.as_str())?;
        }
        Ok(())
    }
}

pub(crate) fn check(
    base: &Path,
    proposed: &Path,
    current: &Path,
    paths: Vec<SnapshotPath>,
    mode: SnapshotTransferMode,
) -> Result<SnapshotPreview, service::SnapshotPreviewError> {
    service::check(base, proposed, current, paths, mode).map(SnapshotPreview)
}

#[cfg(test)]
#[path = "snapshot_preview_tests.rs"]
mod tests;
