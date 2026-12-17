use std::{
    collections::HashMap,
    fs, io,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, Weak},
    thread,
    time::{Duration, Instant},
};

use crate::Workspace;
use agentor_index::{FileSymbols, IndexError, RustSymbolCache};
use ignore::WalkBuilder;
use thiserror::Error;
use tokio::sync::{Semaphore, SemaphorePermit};

use super::{MAX_RAW_BYTES, ReadError, read};

mod watch;

const MAX_FILES: usize = 1024;
const CACHE_BYTES: usize = 16 * 1024 * 1024;
const MAX_SCAN_ENTRIES: usize = 24_000;
const MAX_SCAN_DEPTH: usize = 32;
const MAX_IGNORE_BYTES: u64 = 512 * 1024;
const MAX_SCAN_TIME: Duration = Duration::from_secs(2);
const SCAN_INTERVAL: Duration = Duration::from_secs(60);
const EVENT_SCAN_INTERVAL: Duration = Duration::from_secs(2);
const WATCH_CHECK_INTERVAL: Duration = Duration::from_secs(1);
const MAX_WATCH_DIRS: usize = 128;

static SCAN_SLOTS: Semaphore = Semaphore::const_new(2);
static WATCH_SLOTS: Semaphore = Semaphore::const_new(4);
static WORKSPACES: Mutex<Option<HashMap<PathBuf, Weak<Shared>>>> = Mutex::new(None);

/// Shares in-memory declarations only among clients at the same canonical workspace root.
#[derive(Clone)]
pub struct WorkspaceSymbols {
    workspace: Workspace,
    shared: Arc<Shared>,
}

struct Shared {
    cache: RustSymbolCache,
    refresh: Mutex<Refresh>,
}

#[derive(Default)]
struct Refresh {
    last_spawn: Option<Instant>,
    worker: Weak<()>,
}

impl Default for Shared {
    fn default() -> Self {
        Self {
            cache: RustSymbolCache::new(MAX_FILES, CACHE_BYTES),
            refresh: Mutex::default(),
        }
    }
}

#[derive(Debug, Error)]
pub enum LoadError {
    #[error(transparent)]
    Read(#[from] ReadError),
    #[error(transparent)]
    Index(#[from] IndexError),
}

impl WorkspaceSymbols {
    pub fn open(workspace: &Workspace) -> Self {
        let shared = WORKSPACES.lock().ok().map(|mut workspaces| {
            let workspaces = workspaces.get_or_insert_with(HashMap::new);
            workspaces.retain(|_, entry| entry.strong_count() > 0);
            if let Some(shared) = workspaces.get(workspace.root()).and_then(Weak::upgrade) {
                return shared;
            }
            let shared = Arc::new(Shared::default());
            workspaces.insert(workspace.root().to_path_buf(), Arc::downgrade(&shared));
            shared
        });
        let index = Self {
            workspace: workspace.clone(),
            shared: shared.unwrap_or_default(),
        };
        index.schedule_scan();
        index
    }

    /// Read first, so a missing, unreadable or changed file never uses older symbols.
    pub fn load(&self, path: &Path) -> Result<Arc<FileSymbols>, LoadError> {
        self.schedule_scan();
        load(&self.shared, &self.workspace, path)
    }

    fn schedule_scan(&self) {
        let Ok(mut refresh) = self.shared.refresh.try_lock() else {
            return;
        };
        if refresh.worker.strong_count() != 0
            || refresh
                .last_spawn
                .is_some_and(|started| started.elapsed() < SCAN_INTERVAL)
        {
            return;
        }
        let Ok(slot) = SCAN_SLOTS.try_acquire() else {
            return;
        };
        let workspace = self.workspace.clone();
        let shared = Arc::downgrade(&self.shared);
        let lifecycle = Arc::new(());
        let worker = Arc::downgrade(&lifecycle);
        let thread = thread::Builder::new().name("agentor-rust-index".into());
        if thread
            .spawn(move || {
                refresh_workspace(&workspace, &shared, slot);
                drop(lifecycle);
            })
            .is_ok()
        {
            refresh.last_spawn = Some(Instant::now());
            refresh.worker = worker;
        }
    }
}

fn refresh_workspace(workspace: &Workspace, shared: &Weak<Shared>, mut slot: SemaphorePermit<'_>) {
    let Ok(_watch_slot) = WATCH_SLOTS.try_acquire() else {
        scan(workspace, shared);
        return;
    };
    let changes = watch::Changes::new();
    let mut watcher = None;
    loop {
        let directories = scan(workspace, shared);
        drop(slot);
        if shared.strong_count() == 0 {
            return;
        }
        let Ok(next) = changes.watch(workspace, &directories) else {
            return;
        };
        // Re-register after reconciliation in case directory identities changed.
        // Keep the old registrations live until their replacements are ready.
        drop(watcher.replace(next));
        let last_scan = Instant::now();
        let mut pending = false;
        slot = loop {
            if pending {
                thread::sleep(WATCH_CHECK_INTERVAL);
            } else {
                pending = changes.wait(WATCH_CHECK_INTERVAL);
            }
            if shared.strong_count() == 0 {
                return;
            }
            let interval = if pending {
                EVENT_SCAN_INTERVAL
            } else {
                SCAN_INTERVAL
            };
            if last_scan.elapsed() >= interval
                && let Ok(slot) = SCAN_SLOTS.try_acquire()
            {
                changes.clear();
                break slot;
            }
        };
    }
}

fn load(
    shared: &Shared,
    workspace: &Workspace,
    path: &Path,
) -> Result<Arc<FileSymbols>, LoadError> {
    let key = path.strip_prefix(workspace.root()).unwrap_or(path);
    shared.cache.load(key, || Ok(read(workspace, path)?))
}

fn scan(workspace: &Workspace, shared: &Weak<Shared>) -> Vec<PathBuf> {
    let deadline = Instant::now() + MAX_SCAN_TIME;
    let mut directories = Vec::new();
    let root = workspace.root();
    // The walk reads ignore files itself; skip directories with linked, special,
    // or oversized rules. Explicit lookups still use Workspace and work there.
    if workspace.resolve(root).as_deref().ok() != Some(root) || !bounded_ignore_rules(root) {
        return directories;
    }
    let mut walk = WalkBuilder::new(root);
    walk.parents(false)
        .git_global(false)
        .git_exclude(false)
        .require_git(false)
        .max_depth(Some(MAX_SCAN_DEPTH))
        .filter_entry(move |entry| {
            Instant::now() < deadline
                && !entry.file_name().eq_ignore_ascii_case(".git")
                && !(entry.file_name().eq_ignore_ascii_case("local")
                    && entry
                        .path()
                        .parent()
                        .and_then(Path::file_name)
                        .is_some_and(|parent| parent.eq_ignore_ascii_case(".agentor")))
                && (!entry.file_type().is_some_and(|kind| kind.is_dir())
                    || bounded_ignore_rules(entry.path()))
        });
    let mut files = 0;
    for entry in walk.build().take(MAX_SCAN_ENTRIES) {
        if Instant::now() >= deadline || files >= MAX_FILES || shared.strong_count() == 0 {
            break;
        }
        let Ok(entry) = entry else { continue };
        let path = entry.path();
        if directories.len() < MAX_WATCH_DIRS - 1
            && entry.depth() != 0
            && entry.file_type().is_some_and(|kind| kind.is_dir())
        {
            directories.push(path.to_path_buf());
        }
        if path.extension().is_some_and(|ext| ext == "rs")
            && entry.file_type().is_some_and(|kind| kind.is_file())
            && entry
                .metadata()
                .is_ok_and(|metadata| metadata.len() <= MAX_RAW_BYTES as u64)
        {
            files += 1;
            let Some(shared) = shared.upgrade() else {
                break;
            };
            let _ = load(&shared, workspace, path);
        }
    }
    directories
}

fn bounded_ignore_rules(directory: &Path) -> bool {
    [".ignore", ".gitignore"].into_iter().all(|name| {
        match fs::symlink_metadata(directory.join(name)) {
            Ok(metadata) => metadata.is_file() && metadata.len() <= MAX_IGNORE_BYTES,
            Err(error) => error.kind() == io::ErrorKind::NotFound,
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn queries_use_current_source_without_waiting_for_notifications() {
        let dir = tempfile::tempdir().unwrap();
        let workspace = Workspace::new(dir.path()).unwrap();
        let index = WorkspaceSymbols::open(&workspace);
        let path = Path::new("lib.rs");
        let file = workspace.root().join(path);

        fs::write(&file, "fn old() {}\n").unwrap();
        let initial = index.load(path).unwrap();
        assert_eq!(initial.symbols()[0].name, "old");

        fs::write(&file, "fn new() {}\n").unwrap();
        assert_eq!(index.load(path).unwrap().symbols()[0].name, "new");

        fs::rename(&file, workspace.root().join("renamed.rs")).unwrap();
        assert!(matches!(index.load(path), Err(LoadError::Read(_))));
        let renamed = index.load(Path::new("renamed.rs")).unwrap();
        assert_eq!(renamed.symbols()[0].name, "new");
    }

    #[test]
    fn background_pass_reuses_unchanged_sources_and_respects_ignore_rules() {
        let dir = tempfile::tempdir().unwrap();
        let workspace = Workspace::new(dir.path()).unwrap();
        let shared = Arc::new(Shared::default());
        let weak = Arc::downgrade(&shared);
        std::fs::write(dir.path().join(".gitignore"), "git_ignored.rs\n").unwrap();
        std::fs::write(dir.path().join(".ignore"), "ignored.rs\nignored/\n").unwrap();
        for path in ["lib.rs", "ignored.rs", "git_ignored.rs"] {
            std::fs::write(dir.path().join(path), "fn old() {}\n").unwrap();
        }

        for directory in ["src", "ignored", ".git", ".agentor/local"] {
            fs::create_dir_all(workspace.root().join(directory)).unwrap();
        }
        let directories = scan(&workspace, &weak);
        assert_eq!(directories, [workspace.root().join("src")]);
        // A previously warmed entry is identical by allocation, not only by value.
        let probe = |path, source| {
            shared
                .cache
                .load::<IndexError>(Path::new(path), || Ok(source))
        };
        let initial = probe("lib.rs", "fn old() {}\n".into()).unwrap();
        let ignored = probe("ignored.rs", "fn sentinel() {}\n".into()).unwrap();
        let git_ignored = probe("git_ignored.rs", "fn sentinel() {}\n".into()).unwrap();
        scan(&workspace, &weak);
        assert!(Arc::ptr_eq(
            &initial,
            &load(&shared, &workspace, Path::new("lib.rs")).unwrap()
        ));
        assert!(Arc::ptr_eq(
            &ignored,
            &probe("ignored.rs", "fn sentinel() {}\n".into()).unwrap()
        ));
        assert!(Arc::ptr_eq(
            &git_ignored,
            &probe("git_ignored.rs", "fn sentinel() {}\n".into()).unwrap()
        ));

        std::fs::write(dir.path().join("lib.rs"), "fn new() {}\n").unwrap();
        scan(&workspace, &weak);
        let updated = probe("lib.rs", "fn new() {}\n".into()).unwrap();
        assert!(!Arc::ptr_eq(&initial, &updated));
        assert_eq!(updated.symbols()[0].name, "new");
    }
}
