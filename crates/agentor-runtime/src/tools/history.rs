use std::{error::Error, fmt, io, path::PathBuf};

use agentor_storage::{
    ChangeSetId, FileChange, FileHistoryStore, FileRevision, FileVersionStore, HistoryPath,
    HistoryWorkspaceId,
};

use agentor_tools::builtin::{FileMutation, Versions, history::Request};

pub(super) fn invoke(
    history: &mut crate::file_history::FileHistory,
    workspace: &agentor_tools::Workspace,
    policy: agentor_core::PermissionPolicy,
    request: Request,
) -> Result<serde_json::Value, Box<dyn Error>> {
    use crate::file_history::{RestoreError, Reversal, ReversalError, recorded_path};
    use serde_json::json;

    let (reversal, args) = match request {
        Request::Read(path) => {
            let result = history.recent_history(&recorded_path(&path)?, 20)?;
            let entries = result.entries.into_iter().map(|entry| {
            let version = |revision: &FileRevision| json!({"path":revision.path.as_str(),"version":revision.version.as_str()});
            json!({"change_set":entry.change_set_id.as_str(), "before":entry.change.before().map(version),"after":entry.change.after().map(version)})
        }).collect::<Vec<_>>();
            return Ok(
                json!({"entries":entries,"has_older":result.coverage == agentor_storage::HistoryCoverage::HasOlder}),
            );
        }
        Request::Restore(args) => {
            use agentor_storage::FileVersionId;
            return Ok(
                match history.restore(
                    workspace,
                    policy,
                    &recorded_path(&args.path)?,
                    &FileVersionId::new(args.current)?,
                    &FileVersionId::new(args.target)?,
                ) {
                    Ok(result) => mutation_data(result),
                    Err(error @ RestoreError::AfterPublication { .. }) => {
                        json!({"status":"published","history_error":error.to_string(),"retry_safe":false})
                    }
                    Err(error) => return Err(error.into()),
                },
            );
        }
        Request::Undo(args) => (Reversal::Undo, args),
        Request::Redo(args) => (Reversal::Redo, args),
    };
    let path = agentor_workspace::SnapshotPath::new(&args.path)?;
    let id = ChangeSetId::new(args.change_set)?;
    Ok(
        match history.reverse(reversal, workspace, policy, id, &path) {
            Ok(result) => mutation_data(result),
            Err(error @ ReversalError::AfterPublication { .. }) => {
                json!({"status":"published","history_error":error.to_string(),"retry_safe":false})
            }
            Err(error) => return Err(error.into()),
        },
    )
}

fn mutation_data(result: crate::file_history::HistoryMutation) -> serde_json::Value {
    use crate::file_history::HistoryMutation;
    use serde_json::json;
    match result {
        HistoryMutation::Unchanged => json!({"status":"unchanged"}),
        HistoryMutation::Applied(change_set) => {
            json!({"status":"applied","change_set":change_set.as_str()})
        }
    }
}

/// Borrows the caller's stores for one dispatch. The version store is written first so the
/// journal cannot reference a version that failed to save. Unreferenced blobs can remain
/// on failure. Dispatchers sharing these stores should serialize their calls if publication
/// order must match journal order.
pub struct HistoryRecording<'a> {
    pub history: &'a mut FileHistoryStore,
    pub versions: &'a mut FileVersionStore,
    pub workspace: &'a HistoryWorkspaceId,
    pub change_set: &'a ChangeSetId,
}

#[derive(Debug)]
pub enum HistoryDispatchError {
    /// The dispatch failed before any file publication was confirmed.
    BeforePublication(Box<dyn Error>),
    /// The editor succeeded; the history could not be completed.
    AfterPublication {
        path: PathBuf,
        change_set: ChangeSetId,
        source: Box<dyn Error>,
    },
}

impl fmt::Display for HistoryDispatchError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::BeforePublication(error) => fmt::Display::fmt(error, formatter),
            Self::AfterPublication {
                path,
                change_set,
                source,
            } => write!(
                formatter,
                "file change was published for {}, but recording history for change set {} failed: {source}",
                path.display(),
                change_set.as_str()
            ),
        }
    }
}

impl Error for HistoryDispatchError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::BeforePublication(source) | Self::AfterPublication { source, .. } => {
                Some(source.as_ref())
            }
        }
    }
}

impl HistoryRecording<'_> {
    pub(super) fn record(
        mut self,
        changes: &mut [FileMutation],
    ) -> Result<(), HistoryDispatchError> {
        let mut changed = changes
            .iter_mut()
            // This journal can only restore project files, not external targets
            // or live Agentor state. A cross-boundary move is not reversible here.
            .filter(|change| {
                let tracked = |path: &std::path::Path| {
                    !path.is_absolute() && !agentor_tools::is_private_state(path)
                };
                tracked(&change.path)
                    && match &change.versions {
                        Versions::Unchanged => false,
                        Versions::Moved { destination, .. } => tracked(destination),
                        _ => true,
                    }
            });
        let Some(first) = changed.next() else {
            return Ok(());
        };
        let path = first.path.clone();
        let result: Result<(), Box<dyn Error>> = (|| {
            let entries = std::iter::once(first)
                .chain(changed)
                .map(|change| self.prepare_entry(change))
                .collect::<Result<Vec<_>, _>>()?;
            self.history
                .record(self.change_set, self.workspace, &entries)?;
            agentor_diagnostics::info!(event = "file_history_recorded", change_set_id = self.change_set.as_str(), path = %path.display(), files = entries.len());
            Ok(())
        })();
        result.map_err(|source| HistoryDispatchError::AfterPublication {
            path,
            change_set: self.change_set.clone(),
            source,
        })
    }

    fn prepare_entry(&mut self, change: &mut FileMutation) -> Result<FileChange, Box<dyn Error>> {
        // The editor resolves the parent against the workspace before publication. Store
        // that relative path with slash separators and the editor's spelling of the leaf.
        let path = history_path(&change.path)?;
        let revision = |version| FileRevision {
            path: path.clone(),
            version,
        };
        let entry = match &mut change.versions {
            Versions::Created(after) => FileChange::Created {
                after: revision(self.versions.put(after.as_bytes())?),
            },
            Versions::Edited { before, after } => FileChange::Modified {
                before: revision(self.versions.put(before.as_bytes())?),
                after: revision(self.versions.put(after.as_bytes())?),
            },
            Versions::Streamed(before, after) => FileChange::Modified {
                before: revision(self.versions.put_stream(before)?),
                after: revision(self.versions.put_stream(after)?),
            },
            Versions::Deleted(before) => FileChange::Deleted {
                before: revision(self.versions.put_stream(before)?),
            },
            Versions::Moved {
                destination,
                version,
                ..
            } => {
                let version = self.versions.put_stream(version)?;
                FileChange::Modified {
                    before: revision(version.clone()),
                    after: FileRevision {
                        path: history_path(destination)?,
                        version,
                    },
                }
            }
            Versions::Unchanged => {
                return Err(io::Error::other("cannot record an unchanged file").into());
            }
        };
        Ok(entry)
    }
}

fn history_path(path: &std::path::Path) -> Result<HistoryPath, Box<dyn Error>> {
    let components = path
        .iter()
        .map(|part| part.to_str())
        .collect::<Option<Vec<_>>>()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "non-UTF-8 history path"))?;
    Ok(HistoryPath::new(components.join("/"))?)
}
