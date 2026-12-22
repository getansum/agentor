//! Workspace file history, snapshot previews and the publication of changes
//! between checkouts. This crate answers one question: which versions of a
//! file are recorded, what would a publication change, and how is it undone?
//!
//! It never runs a model, a tool or a process. Publication is authorized by the
//! caller; this crate only verifies the exact versions and records the outcome.

pub mod file_history;
pub mod git_startup_apply;
pub mod git_startup_check;
pub mod git_summary;
pub mod snapshot_preview;

pub use file_history::{
    FileHistory, HistoryMutation, HistoryOptions, HistoryRecording, HistoryRecordingError,
    LiveCheck, MAX_DETAIL_BYTES, RecordedPathError, RestoreError, Reversal, ReversalError,
    SavedVersions, VersionReadError, as_text, recorded_path,
};
pub use snapshot_preview::{
    Recovery, SnapshotApplyError, SnapshotPreview, SnapshotPreviewError, SnapshotTransferMode,
};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reexports_match_the_module_paths() {
        let _: fn(&str) -> _ = file_history::recorded_path;
        let _: fn(&str) -> _ = recorded_path;
    }
}
