//! Anonymous, bounded spools for ordinary command pipes. A live page addresses
//! the same byte prefix that is eventually saved with the outcome.

use agentor_session_store::AttemptNumber;
use std::{
    collections::BTreeMap,
    fs::File,
    future::Future,
    io::{self, Read, Seek, SeekFrom, Write},
    pin::Pin,
    sync::{
        Arc, Mutex, MutexGuard, OnceLock,
        atomic::{AtomicUsize, Ordering},
    },
    task::{Context, Poll, ready},
};

use tokio::{
    io::AsyncWrite,
    sync::{Semaphore, SemaphorePermit},
    task::{JoinHandle, spawn_blocking},
};

/// Shared by both streams; either one may use any remaining budget. The process
/// scheduler independently limits concurrent background commands.
pub(super) const COMMAND_CAP: usize = 128 * 1024 * 1024;
pub type DiagnosticPage = (Vec<u8>, u64, bool);

// Across sessions and diagnostic owners; covers archival too, until both
// anonymous files and any in-flight readers are gone.
static SPOOL_SLOTS: Semaphore = Semaphore::const_new(5);

#[derive(Clone, Default)]
pub struct LiveOutputs(Arc<Registry>);

#[derive(Default)]
struct Registry {
    spools: Mutex<BTreeMap<AttemptNumber, [Arc<Spool>; 2]>>,
}

pub struct LiveCapture<'a> {
    pub outputs: &'a LiveOutputs,
    pub attempt: Option<&'a OnceLock<AttemptNumber>>,
}

pub(super) async fn slot(
    cancellation: &agentor_process::CancellationToken,
) -> io::Result<SemaphorePermit<'static>> {
    tokio::select! {
        biased;
        () = cancellation.cancelled() => Err(io::ErrorKind::Interrupted.into()),
        slot = SPOOL_SLOTS.acquire() => slot.map_err(io::Error::other),
    }
}

impl LiveOutputs {
    pub fn page(
        &self,
        attempt: AttemptNumber,
        stream: &str,
        offset: u64,
        limit: usize,
    ) -> io::Result<Option<DiagnosticPage>> {
        let stream = match stream {
            "stdout" => 0,
            "stderr" => 1,
            _ => return Ok(None),
        };
        let spool = lock(&self.0.spools)
            .get(&attempt)
            .map(|pair| pair[stream].clone());
        spool.map(|spool| spool.page(offset, limit)).transpose()
    }

    pub(super) fn register(
        &self,
        attempt: AttemptNumber,
        out: &SpoolWriter,
        err: &SpoolWriter,
    ) -> Registration {
        lock(&self.0.spools).insert(attempt, [out.spool.clone(), err.spool.clone()]);
        Registration {
            outputs: self.clone(),
            attempt,
        }
    }
}

/// Keep the entry alive while archive transactions are in flight, even when the
/// async caller goes away. Never retain orphaned files if archival fails.
pub(super) struct Registration {
    outputs: LiveOutputs,
    attempt: AttemptNumber,
}

impl Drop for Registration {
    fn drop(&mut self) {
        lock(&self.outputs.0.spools).remove(&self.attempt);
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

struct Spool(Mutex<State>);

struct State {
    file: File,
    bytes: u64,
    complete: bool,
    _slot: Option<Arc<SemaphorePermit<'static>>>,
}

impl Spool {
    fn page(&self, offset: u64, limit: usize) -> io::Result<DiagnosticPage> {
        let mut state = lock(&self.0);
        if offset > state.bytes && state.complete {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "cursor exceeds retained diagnostic bytes",
            ));
        }
        let remaining = state.bytes.saturating_sub(offset);
        let mut page = vec![0; remaining.min(limit as u64) as usize];
        if !page.is_empty() {
            state.read_exact_at(offset, &mut page)?;
        }
        Ok((page, state.bytes, state.complete))
    }
}

impl State {
    // All seeks and I/O are paired under the same lock; `File::try_clone` would
    // share a file cursor, and Windows' seek_read also moves that cursor.
    fn read_exact_at(&mut self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        self.file.seek(SeekFrom::Start(offset))?;
        self.file.read_exact(buf)
    }

    fn append(&mut self, mut data: &[u8]) -> io::Result<()> {
        self.file.seek(SeekFrom::Start(self.bytes))?;
        while !data.is_empty() {
            match self.file.write(data) {
                Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
                Ok(n) => {
                    self.bytes += n as u64;
                    data = &data[n..];
                }
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => return Err(error),
            }
        }
        Ok(())
    }
}

/// Reads a sealed spool for archival, with a cursor independent of live readers.
pub(super) struct SealedSpool {
    spool: Arc<Spool>,
    offset: u64,
    pub(super) complete: bool,
}

impl Read for SealedSpool {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let mut state = lock(&self.spool.0);
        let n = (state.bytes - self.offset).min(buf.len() as u64) as usize;
        if n > 0 {
            state.read_exact_at(self.offset, &mut buf[..n])?;
            self.offset += n as u64;
        }
        Ok(n)
    }
}

pub(super) struct SpoolWriter {
    spool: Arc<Spool>,
    remaining: Arc<AtomicUsize>,
    pending: Option<(JoinHandle<io::Result<()>>, usize)>,
    truncated: bool,
}

impl SpoolWriter {
    pub(super) fn pair(
        cap: usize,
        slot: Option<SemaphorePermit<'static>>,
    ) -> io::Result<(Self, Self)> {
        let remaining = Arc::new(AtomicUsize::new(cap));
        let slot = slot.map(Arc::new);
        let make = || -> io::Result<Self> {
            Ok(Self {
                spool: Arc::new(Spool(Mutex::new(State {
                    file: tempfile::tempfile()?,
                    bytes: 0,
                    complete: false,
                    _slot: slot.clone(),
                }))),
                remaining: remaining.clone(),
                pending: None,
                truncated: false,
            })
        };
        Ok((make()?, make()?))
    }

    pub(super) async fn seal(
        mut self,
        eof: bool,
        capture_error: Option<io::Error>,
    ) -> (SealedSpool, Option<io::Error>) {
        // A pipe timeout can abandon a pending poll_write after handing its
        // bytes to the blocking pool; finish that write before archiving.
        use tokio::io::AsyncWriteExt;
        let error = self.flush().await.err().or(capture_error);
        let complete = eof && !self.truncated && error.is_none();
        lock(&self.spool.0).complete = complete;
        (
            SealedSpool {
                spool: self.spool,
                offset: 0,
                complete,
            },
            error,
        )
    }

    fn poll_pending(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<usize>> {
        let Some((task, count)) = &mut self.pending else {
            return Poll::Ready(Ok(0));
        };
        let result = ready!(Pin::new(task).poll(cx));
        let count = *count;
        self.pending = None;
        Poll::Ready(result.map_err(io::Error::other)?.map(|()| count))
    }
}

impl AsyncWrite for SpoolWriter {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        data: &[u8],
    ) -> Poll<io::Result<usize>> {
        if self.pending.is_none() {
            // Pipe reads are bounded; cap the copy even if a different caller
            // supplies a larger write. Past the budget, accept and discard so
            // capture continues to drain and never changes child exit status.
            let count = data.len().min(8192);
            let remaining = self
                .remaining
                .try_update(Ordering::Relaxed, Ordering::Relaxed, |n| {
                    Some(n.saturating_sub(count))
                })
                .unwrap_or_default();
            let keep = count.min(remaining);
            self.truncated |= keep < count;
            if keep == 0 {
                return Poll::Ready(Ok(data.len()));
            }
            let data = data[..keep].to_vec();
            let spool = self.spool.clone();
            self.pending = Some((spawn_blocking(move || lock(&spool.0).append(&data)), count));
        }
        self.poll_pending(cx)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.poll_pending(cx).map_ok(|_| ())
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.poll_flush(cx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::AsyncWriteExt;

    #[tokio::test]
    #[cfg(unix)]
    async fn capped_mirrors_drain_both_pipes_and_keep_the_exit_code() -> io::Result<()> {
        use agentor_process::{CancellationToken, ExecRequest, OutputMirror, exec_with_output};
        use std::ffi::OsString;

        let cap = 32;
        let (mut stdout, mut stderr) = SpoolWriter::pair(cap, None)?;
        let mut out = OutputMirror {
            writer: &mut stdout,
            error: None,
        };
        let mut err = OutputMirror {
            writer: &mut stderr,
            error: None,
        };
        let result = exec_with_output(
            ExecRequest {
                program: "/bin/sh".into(),
                args: [
                    "-c",
                    "printf '%0100000d' 0; printf '%0100000d' 0 >&2; exit 7",
                ]
                .map(OsString::from)
                .to_vec(),
                current_dir: None,
                timeout: Some(std::time::Duration::from_secs(5)),
                output_limit: 64,
            },
            CancellationToken::new(),
            Some((&mut out, &mut err)),
        )
        .await
        .map_err(io::Error::other)?;
        assert_eq!(result.status.and_then(|status| status.code()), Some(7));
        assert!(result.stdout.reached_eof && result.stderr.reached_eof);
        assert!(result.stdout.truncated && result.stderr.truncated);
        let out_error = out.error;
        let err_error = err.error;
        let (mut stdout, out_error) = stdout.seal(true, out_error).await;
        let (mut stderr, err_error) = stderr.seal(true, err_error).await;
        assert!(out_error.is_none() && err_error.is_none());
        assert!(!stdout.complete && !stderr.complete);
        let mut saved = vec![];
        stdout.read_to_end(&mut saved)?;
        stderr.read_to_end(&mut saved)?;
        assert_eq!(saved, vec![b'0'; cap]);
        Ok(())
    }

    #[tokio::test]
    async fn pages_preserve_offsets_and_both_streams_share_a_hard_cap() -> io::Result<()> {
        let live = LiveOutputs::default();
        let (mut stdout, mut stderr) = SpoolWriter::pair(16, None)?;
        let registration = live.register(7, &stdout, &stderr);
        stdout.write_all(b"before").await?;
        let first = live.page(7, "stdout", 0, 16)?.unwrap();
        assert_eq!(first, (b"before".to_vec(), 6, false));
        assert_eq!(
            live.page(7, "stdout", first.1, 16)?,
            Some((vec![], 6, false))
        );
        assert_eq!(
            live.page(7, "stdout", first.1 + 1, 16)?,
            Some((vec![], 6, false))
        );
        stderr.write_all(b"err").await?;
        stdout.write_all(b"-after-omitted").await?;
        stderr.write_all(b"ignored").await?;
        let offset = first.1;
        assert_eq!(
            live.page(7, "stdout", offset, 16)?,
            Some((b"-after-".to_vec(), 13, false))
        );
        let (mut stdout, error) = stdout.seal(true, None).await;
        assert!(error.is_none());
        assert!(!stdout.complete);
        let (mut stderr, error) = stderr.seal(true, None).await;
        assert!(error.is_none());
        assert!(!stderr.complete);
        let mut saved = vec![];
        stdout.read_to_end(&mut saved)?;
        assert_eq!(saved, b"before-after-");
        saved.clear();
        stderr.read_to_end(&mut saved)?;
        assert_eq!(saved, b"err");
        drop(registration);
        assert!(live.page(7, "stdout", offset, 16)?.is_none());
        Ok(())
    }

    #[tokio::test]
    async fn spool_slots_outlive_registration_but_not_the_last_file() -> io::Result<()> {
        use std::time::Duration;

        let deadline = Duration::from_secs(8);
        let cancel = agentor_process::CancellationToken::new();
        // Reserve the entire shared budget atomically, so other tests using
        // the same limiter cannot interleave partial acquisitions.
        let mut slots = tokio::time::timeout(deadline, SPOOL_SLOTS.acquire_many(5))
            .await?
            .map_err(io::Error::other)?;
        let (stdout, stderr) = SpoolWriter::pair(16, slots.split(1))?;
        let owner = LiveOutputs::default();
        let other_owner = LiveOutputs::default();
        let registration = owner.register(7, &stdout, &stderr);
        assert!(other_owner.page(7, "stdout", 0, 16)?.is_none());
        drop(registration);
        drop(stdout);
        assert!(SPOOL_SLOTS.try_acquire().is_err());

        let waiting = slot(&cancel);
        tokio::pin!(waiting);
        assert!(futures_util::poll!(&mut waiting).is_pending());
        cancel.cancel();
        assert_eq!(
            waiting.await.unwrap_err().kind(),
            io::ErrorKind::Interrupted
        );

        drop(stderr);
        drop(slots);
        drop(
            tokio::time::timeout(deadline, slot(&agentor_process::CancellationToken::new()))
                .await??,
        );
        Ok(())
    }
}
