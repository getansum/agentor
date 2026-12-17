//! Локальная модель рабочего пространства, размещения агента и снимка файлов.

mod identity;
mod placement;
mod snapshot;
mod snapshot_capture;
mod snapshot_diff;
mod snapshot_transfer;

pub use identity::{InvalidWorkspaceId, WorkspaceId, WorkspaceRoot, WorkspaceRootError};
pub use placement::{Workspace, WorkspacePlacement, WorkspacePlacementError, WorkspaceStrategy};
pub use snapshot::{
    InvalidSnapshotPath, SnapshotChange, SnapshotEntry, SnapshotPath, SnapshotPlan,
    SnapshotPlanError,
};
pub use snapshot_capture::SnapshotCaptureError;
pub use snapshot_diff::{SnapshotDiffError, SnapshotDifference, SnapshotTransition};
pub use snapshot_transfer::StrictTransferError;
