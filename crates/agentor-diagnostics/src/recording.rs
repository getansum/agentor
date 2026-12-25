//! Process-local recorder: queue, writer thread and run markers.
#[cfg(test)]
mod tests;
use crate::{layer::DiagnosticsLayer, store::Store};
use serde_json::{Value, json};
use std::{
    io,
    path::{Path, PathBuf},
    sync::{
        Arc, OnceLock, Weak,
        atomic::{AtomicU64, Ordering::Relaxed},
        mpsc::{Receiver, SyncSender, sync_channel},
    },
    thread::{self, JoinHandle},
    time::Instant,
};
use tracing_subscriber::prelude::*;

const DIRECTORY: &str = "AGENTOR_DIAGNOSTICS";

/// Where this user's diagnostics are kept, outside every project. An absolute
/// `AGENTOR_DIAGNOSTICS` names another directory.
pub fn directory() -> io::Result<PathBuf> {
    if let Some(path) = std::env::var_os(DIRECTORY).filter(|path| !path.is_empty()) {
        let path = PathBuf::from(path);
        return if path.is_absolute() {
            Ok(path)
        } else {
            Err(io::Error::other(format!("{DIRECTORY} is not absolute")))
        };
    }
    std::env::home_dir()
        .filter(|p| p.is_absolute())
        // Never create a .agentor marker: it changes workspace discovery below HOME.
        .map(|p| p.join(".local/state/agentor/diagnostics"))
        .ok_or_else(|| io::Error::other("no absolute home directory"))
}

pub(crate) struct Record {
    pub elapsed_us: u64,
    pub operation: i64,
    pub parent: i64,
    pub name: &'static str,
    pub fields: Value,
    pub content: Option<Vec<u8>>,
}

pub(crate) struct Recorder {
    start: Instant,
    tx: SyncSender<Record>,
    /// Records the queue or the database did not take.
    dropped: Arc<AtomicU64>,
}
static ACTIVE: OnceLock<Weak<Recorder>> = OnceLock::new();
pub(crate) fn active() -> Option<Arc<Recorder>> {
    ACTIVE.get()?.upgrade()
}
impl Recorder {
    pub fn lost(&self) {
        self.dropped.fetch_add(1, Relaxed);
    }
    pub fn emit(
        &self,
        operation: i64,
        parent: i64,
        name: &'static str,
        fields: Value,
        content: Option<Vec<u8>>,
    ) {
        let elapsed_us = self.start.elapsed().as_micros() as u64;
        if self
            .tx
            .try_send(Record {
                elapsed_us,
                operation,
                parent,
                name,
                fields,
                content,
            })
            .is_err()
        {
            self.lost();
        }
    }
}

/// Stores queued records until the recorder is dropped. Failures are counted and
/// reported inside the run on the next successful append.
fn drain(mut store: Store, rx: Receiver<Record>, dropped: &AtomicU64, start: Instant) {
    let mut failures = 0u64;
    // Failed records not yet visible in the stored report.
    let mut unreported = 0u64;
    let mut batch = Vec::with_capacity(64);
    while let Ok(first) = rx.recv() {
        batch.push(first);
        batch.extend(rx.try_iter().take(63));
        match store.append(&batch) {
            Ok(()) => {
                if unreported > 0
                    && store
                        .append(&[marker(
                            start,
                            "recording_write_failed",
                            json!({"count":unreported}),
                        )])
                        .is_ok()
                {
                    unreported = 0;
                }
            }
            Err(error) => {
                failures += 1;
                unreported += batch.len() as u64;
                dropped.fetch_add(batch.len() as u64, Relaxed);
                // Said once: the report counts the rest.
                if failures == 1 {
                    eprintln!("agentor-diagnostics: cannot write events: {error}");
                }
            }
        }
        batch.clear();
    }
    let _ = store.append(&[marker(
        start,
        "recording_closed",
        json!({"dropped":dropped.load(Relaxed),"write_failures":failures}),
    )]);
}

/// Run-level marker written by the worker itself, outside the tracing layer.
fn marker(start: Instant, name: &'static str, fields: Value) -> Record {
    Record {
        elapsed_us: start.elapsed().as_micros() as u64,
        operation: 0,
        parent: 0,
        name,
        fields,
        content: None,
    }
}

/// Keep alive until the client exits. The subscriber only holds a weak reference.
#[must_use]
pub struct Guard(Option<(Arc<Recorder>, JoinHandle<()>)>);
impl Drop for Guard {
    fn drop(&mut self) {
        // Everything recorded so far is stored before the process ends.
        if let Some((recorder, worker)) = self.0.take() {
            drop(recorder);
            let _ = worker.join();
        }
    }
}

/// One client per process. No settings from the project or model are consulted.
pub fn start(dir: &Path) -> io::Result<Guard> {
    let run = i64::from_ne_bytes(
        getrandom::u64()
            .map_err(|_| io::Error::other("cannot create run ID"))?
            .to_ne_bytes(),
    ) & i64::MAX;
    let store = Store::open(dir, run)?;
    let (tx, rx) = sync_channel::<Record>(4096);
    let dropped = Arc::new(AtomicU64::new(0));
    let start = Instant::now();
    let recorder = Arc::new(Recorder {
        start,
        tx,
        dropped: Arc::clone(&dropped),
    });
    let worker = thread::Builder::new()
        .name("diagnostics".into())
        .spawn(move || drain(store, rx, &dropped, start))?;
    tracing::subscriber::set_global_default(
        tracing_subscriber::registry().with(DiagnosticsLayer::default()),
    )
    .map_err(io::Error::other)?;
    ACTIVE
        .set(Arc::downgrade(&recorder))
        .map_err(|_| io::Error::other("diagnostics already installed"))?;
    recorder.emit(0,0,"recording_started",json!({"version":env!("CARGO_PKG_VERSION"),"os":std::env::consts::OS,"arch":std::env::consts::ARCH}),None);
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |panic| {
        if let Some(r) = active() {
            r.emit(0, 0, "panic", json!({}), None);
        }
        previous(panic);
    }));
    Ok(Guard(Some((recorder, worker))))
}
