//! Встроенные инструменты агента и операции над рабочей директорией.
//!
//! Ошибки чтения или обхода возвращаются через `std::io::Result`.
//! Усечение из-за лимитов отмечается в успешном результате.

#[cfg(feature = "builtin")]
pub mod builtin;

mod directory;
mod hashline;
mod merge;
mod mutation;
mod read_batch;
mod replacement;
mod search;
pub mod skills;
mod snapshot_merge;
mod snapshot_publication;
mod text;
mod undo;
mod walk;
mod workspace;

pub use directory::{DirectoryEntryKind, DirectoryPage};
pub use hashline::{Hashline, HashlineError, HashlineLine, HashlineRef, HashlineReplacement};
pub use merge::{MergeConflict, MergeSnapshots, merge_text};
pub use mutation::{
    AutoMergeError, ConfirmedEdit, ConfirmedWrite, EditFile, EditPage, EditViewLine, FileSnapshot,
    HashlineEditError, HashlineEditMode, LineEdit, MutationError, PlannedEdit, StreamEdit,
    WriteMode,
};
pub use replacement::Replacement;
pub use search::{GrepLine, GrepMode, GrepOptions, GrepPage, GrepRow, SearchOptions, SearchResult};
pub use snapshot_merge::{
    SnapshotAutoMergeEdit, SnapshotAutoMergeError, preflight_auto_merge_transfer,
};
pub use snapshot_publication::{
    SnapshotPlanPublicationError, SnapshotPublicationError, SnapshotPublicationPreflightError,
    preflight_snapshot_publication,
};
pub use text::{OutputLimits, ReadOptions, ReadResult, TextLine};
pub use undo::{TextModification, UndoConflict, undo_text};
pub use workspace::{Workspace, is_private_state};

#[cfg(test)]
mod mutation_tests;
#[cfg(test)]
mod tests;
