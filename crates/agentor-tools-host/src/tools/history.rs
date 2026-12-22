use std::{error::Error, io};

use agentor_storage::{ChangeSetId, FileChange, FileRevision, HistoryPath};

use agentor_tools::builtin::{FileMutation, Versions, history::Request};

pub use agentor_workspace_change::{
    HistoryRecording, HistoryRecordingError as HistoryDispatchError,
};

pub(super) fn invoke(
    history: &mut agentor_workspace_change::file_history::FileHistory,
    workspace: &agentor_tools::Workspace,
    policy: agentor_core::PermissionPolicy,
    request: Request,
) -> Result<serde_json::Value, Box<dyn Error>> {
    use agentor_workspace_change::file_history::{
        RestoreError, Reversal, ReversalError, recorded_path,
    };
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

fn mutation_data(
    result: agentor_workspace_change::file_history::HistoryMutation,
) -> serde_json::Value {
    use agentor_workspace_change::file_history::HistoryMutation;
    use serde_json::json;
    match result {
        HistoryMutation::Unchanged => json!({"status":"unchanged"}),
        HistoryMutation::Applied(change_set) => {
            json!({"status":"applied","change_set":change_set.as_str()})
        }
    }
}

/// Records the published mutations of one dispatch under its change set.
/// The version store is written first so the journal cannot reference a version
/// that failed to save.
pub(super) fn record(
    mut recording: HistoryRecording<'_>,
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
            .map(|change| prepare_entry(&mut recording, change))
            .collect::<Result<Vec<_>, _>>()?;
        recording
            .history
            .record(recording.change_set, recording.workspace, &entries)?;
        agentor_diagnostics::info!(event = "file_history_recorded", change_set_id = recording.change_set.as_str(), path = %path.display(), files = entries.len());
        Ok(())
    })();
    result.map_err(|source| HistoryDispatchError::AfterPublication {
        path,
        change_set: recording.change_set.clone(),
        source,
    })
}

fn prepare_entry(
    recording: &mut HistoryRecording<'_>,
    change: &mut FileMutation,
) -> Result<FileChange, Box<dyn Error>> {
    let HistoryRecording { versions, .. } = recording;
    // The editor resolves the parent against the workspace before publication. Store
    // that relative path with slash separators and the editor's spelling of the leaf.
    let path = history_path(&change.path)?;
    let revision = |version| FileRevision {
        path: path.clone(),
        version,
    };
    let entry = match &mut change.versions {
        Versions::Created(after) => FileChange::Created {
            after: revision(versions.put(after.as_bytes())?),
        },
        Versions::Edited { before, after } => FileChange::Modified {
            before: revision(versions.put(before.as_bytes())?),
            after: revision(versions.put(after.as_bytes())?),
        },
        Versions::Streamed(before, after) => FileChange::Modified {
            before: revision(versions.put_stream(before)?),
            after: revision(versions.put_stream(after)?),
        },
        Versions::Deleted(before) => FileChange::Deleted {
            before: revision(versions.put_stream(before)?),
        },
        Versions::Moved {
            destination,
            version,
            ..
        } => {
            let version = versions.put_stream(version)?;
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

fn history_path(path: &std::path::Path) -> Result<HistoryPath, Box<dyn Error>> {
    let components = path
        .iter()
        .map(|part| part.to_str())
        .collect::<Option<Vec<_>>>()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "non-UTF-8 history path"))?;
    Ok(HistoryPath::new(components.join("/"))?)
}
