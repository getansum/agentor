//! Process-local recorder: queue, writer thread and run markers.
#[cfg(test)]
mod tests;
use crate::{AppendError, layer::DiagnosticsLayer, store::Store};
use serde_json::{Value, json};
use std::{
    io,
    path::{Path, PathBuf},
    sync::{
        Arc, OnceLock, Weak,
        atomic::{AtomicU64, AtomicUsize, Ordering::Relaxed},
        mpsc::{Receiver, SyncSender, sync_channel},
    },
    thread::{self, JoinHandle},
    time::Instant,
};
use tracing_subscriber::prelude::*;

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum Mode {
    Off,
    #[default]
    Standard,
    Full,
}

pub fn directory() -> io::Result<PathBuf> {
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

const CONTENT_LIMIT: usize = 64 * 1024 * 1024;
struct Health {
    dropped: AtomicU64,
    bytes: AtomicUsize,
}
pub(crate) struct Recorder {
    start: Instant,
    pub full: bool,
    tx: SyncSender<Record>,
    health: Arc<Health>,
}
static ACTIVE: OnceLock<Weak<Recorder>> = OnceLock::new();
pub(crate) fn active() -> Option<Arc<Recorder>> {
    ACTIVE.get()?.upgrade()
}
impl Recorder {
    pub fn lost(&self) {
        self.health.dropped.fetch_add(1, Relaxed);
    }
    pub fn emit(
        &self,
        operation: i64,
        parent: i64,
        name: &'static str,
        fields: Value,
        content: Option<Vec<u8>>,
    ) {
        let bytes = content.as_ref().map_or(0, Vec::len);
        if bytes > 0
            && self
                .health
                .bytes
                .fetch_update(Relaxed, Relaxed, |n| {
                    n.checked_add(bytes).filter(|sum| *sum <= CONTENT_LIMIT)
                })
                .is_err()
        {
            self.lost();
            return;
        }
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
            self.health.bytes.fetch_sub(bytes, Relaxed);
            self.lost();
        }
    }
}

/// How the writer ended.
#[derive(Debug, Eq, PartialEq)]
pub(super) enum Outcome {
    /// The sender was dropped and recording_closed was stored (or attempted).
    Closed,
    /// The run row disappeared; nothing more can be written.
    RunRemoved,
}

/// Store queued records until the recorder is dropped. Failures are counted and
/// reported inside the run on the next successful append; a vanished run ends
/// the loop early so the process stops paying for inserts that cannot succeed.
fn drain(mut store: Store, rx: Receiver<Record>, health: &Health, start: Instant) -> Outcome {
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
            Err(AppendError::RunRemoved) => {
                // Retention or `clear` dropped this run while the process was
                // recording. Every later insert fails the same way, so stop instead
                // of losing each batch; there is no row left for recording_closed.
                eprintln!(
                    "agentor-diagnostics: this run was removed from the database, recording stopped"
                );
                // Everything still queued is lost too; release its content budget.
                let queued = release(rx.try_iter(), health);
                let lost = release(batch.drain(..), health) + queued;
                health.dropped.fetch_add(lost as u64, Relaxed);
                return Outcome::RunRemoved;
            }
            Err(AppendError::Io(error)) => {
                failures += 1;
                unreported += batch.len() as u64;
                health.dropped.fetch_add(batch.len() as u64, Relaxed);
                eprintln!("agentor-diagnostics: cannot write events: {error}");
            }
        }
        release(batch.drain(..), health);
    }
    let _ = store.append(&[marker(
        start,
        "recording_closed",
        json!({"dropped":health.dropped.load(Relaxed),"write_failures":failures}),
    )]);
    Outcome::Closed
}

/// Return the content budget of records that will not be stored; yields how many.
fn release(records: impl IntoIterator<Item = Record>, health: &Health) -> usize {
    let mut lost = 0;
    for record in records {
        if let Some(data) = record.content {
            health.bytes.fetch_sub(data.len(), Relaxed);
        }
        lost += 1;
    }
    lost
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
        if let Some((recorder, worker)) = self.0.take() {
            drop(recorder);
            let _ = worker.join();
        }
    }
}

/// One client per process. No settings from the project or model are consulted.
pub fn start(dir: &Path, mode: Mode) -> io::Result<Guard> {
    if mode == Mode::Off {
        return Ok(Guard(None));
    }
    let full = mode == Mode::Full;
    let run = i64::from_ne_bytes(
        getrandom::u64()
            .map_err(|_| io::Error::other("cannot create run ID"))?
            .to_ne_bytes(),
    ) & i64::MAX;
    let store = Store::open(dir, run, full)?;
    let (tx, rx) = sync_channel::<Record>(4096);
    let health = Arc::new(Health {
        dropped: AtomicU64::new(0),
        bytes: AtomicUsize::new(0),
    });
    let start = Instant::now();
    let recorder = Arc::new(Recorder {
        start,
        full,
        tx,
        health: health.clone(),
    });
    let worker = thread::Builder::new()
        .name("diagnostics".into())
        .spawn(move || {
            let _ = drain(store, rx, &health, start);
        })?;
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
