//! Native notification hints. Event paths are never used to load source.

use std::{
    fs,
    path::{Path, PathBuf},
    sync::mpsc::{Receiver, SyncSender, sync_channel},
    time::Duration,
};

use notify::{
    Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher,
    event::{AccessKind, AccessMode, MetadataKind, ModifyKind},
};

use crate::Workspace;

pub(super) struct Changes {
    sender: SyncSender<()>,
    receiver: Receiver<()>,
}

impl Changes {
    pub(super) fn new() -> Self {
        let (sender, receiver) = sync_channel(1);
        Self { sender, receiver }
    }

    pub(super) fn watch(
        &self,
        workspace: &Workspace,
        directories: &[PathBuf],
    ) -> notify::Result<RecommendedWatcher> {
        let sender = self.sender.clone();
        let mut watcher = notify::recommended_watcher(move |event: notify::Result<Event>| {
            if event.as_ref().map_or(true, needs_scan) {
                let _ = sender.try_send(());
            }
        })?;
        let mut paths = watcher.paths_mut();
        let root = workspace.root();
        if !watchable(workspace, root) {
            return Err(notify::Error::path_not_found().add_path(root.to_path_buf()));
        }
        paths.add(root, RecursiveMode::NonRecursive)?;
        for directory in directories {
            // The directory may have been replaced since the walk.
            if watchable(workspace, directory) {
                let _ = paths.add(directory, RecursiveMode::NonRecursive);
            }
        }
        paths.commit()?;
        Ok(watcher)
    }

    pub(super) fn wait(&self, timeout: Duration) -> bool {
        self.receiver.recv_timeout(timeout).is_ok()
    }

    pub(super) fn clear(&self) {
        let _ = self.receiver.try_recv();
    }
}

fn watchable(workspace: &Workspace, directory: &Path) -> bool {
    // FSEvents requires UTF-8 paths. Also reject links and directories that no
    // longer resolve to the path reached by the workspace walk.
    (!cfg!(target_os = "macos") || directory.to_str().is_some())
        && fs::symlink_metadata(directory).is_ok_and(|metadata| metadata.is_dir())
        && workspace.resolve(directory).as_deref().ok() == Some(directory)
}

fn needs_scan(event: &Event) -> bool {
    event.need_rescan()
        || match event.kind {
            EventKind::Access(kind) => kind == AccessKind::Close(AccessMode::Write),
            EventKind::Modify(ModifyKind::Metadata(MetadataKind::AccessTime)) => false,
            _ => true,
        }
}

#[cfg(test)]
mod tests {
    use notify::event::{CreateKind, Flag};

    use super::*;

    #[test]
    fn notifications_ignore_reads_and_keep_rescan_requests() {
        let mut event = Event::new(EventKind::Access(AccessKind::Close(AccessMode::Read)));
        assert!(!needs_scan(&event));
        event = event.set_flag(Flag::Rescan);
        assert!(needs_scan(&event));
        let write = Event::new(EventKind::Access(AccessKind::Close(AccessMode::Write)));
        assert!(needs_scan(&write));
        assert!(needs_scan(&Event::new(EventKind::Create(CreateKind::File))));
        assert!(!needs_scan(&Event::new(EventKind::Modify(
            ModifyKind::Metadata(MetadataKind::AccessTime),
        ))));
    }

    #[test]
    #[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]
    fn native_watcher_signals_changes_in_discovered_directory() {
        let dir = tempfile::tempdir().unwrap();
        let workspace = Workspace::new(dir.path()).unwrap();
        let source_dir = workspace.root().join("src");
        fs::create_dir(&source_dir).unwrap();
        let changes = Changes::new();
        let _watcher = changes
            .watch(&workspace, std::slice::from_ref(&source_dir))
            .unwrap();
        fs::write(source_dir.join("lib.rs"), "fn changed() {}\n").unwrap();
        assert!(changes.wait(Duration::from_secs(10)));
    }
}
