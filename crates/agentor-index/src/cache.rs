use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

use crate::{FileSymbols, IndexError};

/// A bounded cache of parsed Rust snapshots. Use one cache per workspace.
///
/// The caller supplies a consistent file key and loads a complete source snapshot
/// on every lookup. Cached declarations are reused only for matching content.
/// Loading and parsing happen outside the cache lock.
pub struct RustSymbolCache {
    max_files: usize,
    max_bytes: usize,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    files: HashMap<PathBuf, Entry>,
    bytes: usize,
    access: u64,
}

struct Entry {
    digest: blake3::Hash,
    parsed: Arc<FileSymbols>,
    bytes: usize,
    last_access: u64,
}

impl RustSymbolCache {
    /// Bounds the number of cached files and the estimated size of their declarations.
    /// Snapshots that do not fit are still returned to the caller.
    pub fn new(max_files: usize, max_bytes: usize) -> Self {
        Self {
            max_files,
            max_bytes,
            state: Mutex::default(),
        }
    }

    /// Read and parse a file, or reuse its parsed declarations if the source is unchanged.
    /// A slow lookup cannot replace a snapshot published while it was in progress.
    pub fn load<E: From<IndexError>>(
        &self,
        path: &Path,
        read: impl FnOnce() -> Result<String, E>,
    ) -> Result<Arc<FileSymbols>, E> {
        let observed = self
            .state
            .lock()
            .ok()
            .and_then(|state| state.files.get(path).map(|entry| Arc::clone(&entry.parsed)));
        let source = read().inspect_err(|_| {
            if let Ok(mut state) = self.state.lock()
                && state.is_current(path, observed.as_ref())
            {
                state.remove(path);
            }
        })?;
        let digest = blake3::hash(source.as_bytes());
        if let Ok(mut state) = self.state.lock()
            && let Some(current) = state.get(path, digest)
        {
            return Ok(current);
        }

        let parsed = Arc::new(FileSymbols::parse_rust(path, &source)?);
        let bytes = size_of::<Entry>()
            + size_of::<FileSymbols>()
            + path.as_os_str().len()
            + parsed.retained_bytes();
        let Ok(mut state) = self.state.lock() else {
            return Ok(parsed);
        };
        if let Some(current) = state.get(path, digest) {
            return Ok(current);
        }
        if !state.is_current(path, observed.as_ref()) {
            return Ok(parsed);
        }
        state.remove(path);
        if self.max_files != 0 && bytes <= self.max_bytes {
            state.make_room(bytes, self.max_files, self.max_bytes);
            let last_access = state.next_access();
            state.files.insert(
                path.to_path_buf(),
                Entry {
                    digest,
                    parsed: Arc::clone(&parsed),
                    bytes,
                    last_access,
                },
            );
            state.bytes += bytes;
        }
        Ok(parsed)
    }
}

impl State {
    fn is_current(&self, path: &Path, observed: Option<&Arc<FileSymbols>>) -> bool {
        let current = self.files.get(path).map(|entry| Arc::as_ptr(&entry.parsed));
        current == observed.map(Arc::as_ptr)
    }

    fn get(&mut self, path: &Path, digest: blake3::Hash) -> Option<Arc<FileSymbols>> {
        let now = self.next_access();
        let entry = self
            .files
            .get_mut(path)
            .filter(|entry| entry.digest == digest)?;
        entry.last_access = now;
        Some(Arc::clone(&entry.parsed))
    }

    fn make_room(&mut self, bytes: usize, max_files: usize, max_bytes: usize) {
        while self.files.len() >= max_files || bytes > max_bytes - self.bytes {
            let Some((oldest, _)) = self.files.iter().min_by_key(|(_, entry)| entry.last_access)
            else {
                break;
            };
            let oldest = oldest.clone();
            self.remove(&oldest);
        }
    }

    fn next_access(&mut self) -> u64 {
        self.access = self.access.saturating_add(1);
        self.access
    }

    fn remove(&mut self, path: &Path) {
        if let Some(entry) = self.files.remove(path) {
            self.bytes -= entry.bytes;
        }
    }
}
