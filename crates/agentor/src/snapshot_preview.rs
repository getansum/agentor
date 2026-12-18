use std::{fmt, path::Path};

use agentor_runtime::{SnapshotPath, snapshot_preview as service};

/// Reconcile the original databases without recapturing or applying the transfer.
pub(crate) fn recover(
    current: &Path,
    options: crate::cli::HistoryOptions,
) -> Result<(), Box<dyn std::error::Error>> {
    let root = agentor_runtime::WorkspaceRoot::new(current)?;
    for database in [&options.journal_database, &options.version_database] {
        if !database.metadata()?.is_file() {
            return Err(format!("Expected an existing database file: {database:?}").into());
        }
    }
    let mut results = options.open()?.recover_snapshot_publications(&root)?;
    results.sort_by(|a, b| a.change_set.as_str().cmp(b.change_set.as_str()));
    if results.is_empty() {
        println!("No standalone snapshot receipts found for this workspace.");
    }
    let mut unknown = false;
    for result in results {
        println!("Snapshot operation: {:?}", result.change_set.as_str());
        for path in result.confirmed {
            println!("Confirmed {:?}", path.as_str());
        }
        for path in result.unknown_paths {
            unknown = true;
            eprintln!(
                "Outcome unknown for {:?}: {:?}",
                result.change_set.as_str(),
                path.as_str()
            );
        }
    }
    if unknown {
        return Err("Inspect unknown paths manually. Recovery did not replay any writes.".into());
    }
    Ok(())
}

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
