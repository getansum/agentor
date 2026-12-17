//! Операции с репозиториями через Git CLI.

mod check_worktree;
mod commit_file;
mod oid;
mod path;
mod repository;
mod status;
mod worktree;

pub use check_worktree::CheckWorktreeError;
pub use commit_file::{CommitEntryKind, CommitFile, CommitReader, ReadCommitFileError};
pub use oid::{CommitOid, InvalidCommitOid};
pub use path::{InvalidRepositoryPath, RepositoryPath};
pub use repository::{AddWorktreeError, GitError, GitOperation, Repository};
pub use status::{
    Change, Conflict, RenameKind, RepositoryStatus, StatusEntry, SubmoduleStatus, TrackedChanges,
};
pub use worktree::{Worktree, WorktreeFlag, WorktreeHead};
