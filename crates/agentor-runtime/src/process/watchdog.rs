//! Bounded evidence from live pipes. Output is untrusted: it can inform a
//! review, never authorize an operation or extend its absolute deadline.
use std::{
    collections::VecDeque,
    io,
    pin::Pin,
    sync::{Arc, Mutex},
    task::{Context, Poll},
    time::Duration,
};

use agentor_process::{
    CancellationToken, ExecOutcome, ExecRequest, ExecTermination, LocalExecError, OutputMirror,
    exec_with_output,
};
use serde_json::{Value, json};
use tokio::{io::AsyncWrite, time::Instant};

const TAIL: usize = 2048;

#[derive(Clone, Copy)]
struct Policy {
    total: Duration,
    unchanged: Option<Duration>,
}

fn seconds(key: &str, default: u32) -> Duration {
    Duration::from_secs(
        std::env::var(key)
            .ok()
            .and_then(|s| s.parse::<u32>().ok())
            .filter(|n| *n > 0)
            .unwrap_or(default)
            .into(),
    )
}

impl Policy {
    fn new(check: bool) -> Self {
        if check {
            Self {
                total: seconds("AGENTOR_CHECK_TIMEOUT_SECS", 1800),
                unchanged: Some(seconds("AGENTOR_CHECK_IDLE_SECS", 600)),
            }
        } else {
            Self {
                total: seconds("AGENTOR_COMMAND_TIMEOUT_SECS", 3600),
                unchanged: None,
            }
        }
    }
}

/// Classification only selects a deadline. The trusted named-check protocol
/// remains the sole source of integration evidence.
pub(crate) fn is_test(command: &agentor_tools::builtin::commands::Command) -> bool {
    use agentor_tools::builtin::commands::Command;
    fn runner<'a>(mut words: impl Iterator<Item = &'a str>) -> bool {
        let Some(program) =
            words.find(|w| !w.contains('=') && !matches!(*w, "env" | "exec" | "command" | "&"))
        else {
            return false;
        };
        let name = program
            .trim_matches(['\'', '"'])
            .rsplit(['/', '\\'])
            .next()
            .unwrap_or_default()
            .to_ascii_lowercase();
        let name = name.strip_suffix(".exe").unwrap_or(&name);
        match name {
            "pytest" | "jest" | "vitest" | "ctest" | "phpunit" | "rspec" | "tox" | "nextest" => {
                true
            }
            "python" | "python3" | "py" => {
                words.take(3).any(|s| matches!(s, "pytest" | "unittest"))
            }
            "cargo" | "go" | "npm" | "pnpm" | "yarn" | "bun" | "dotnet" | "gradle" | "gradlew"
            | "mvn" | "make" | "node" | "npx" => words.take_while(|w| *w != "--").any(|w| {
                matches!(
                    w,
                    "test" | "tests" | "nextest" | "jest" | "vitest" | "--test"
                ) || w.starts_with("test:")
            }),
            _ => false,
        }
    }
    match command {
        Command::Exec(args) => runner(
            std::iter::once(args.program.to_str().unwrap_or_default())
                .chain(args.args.iter().map(String::as_str)),
        ),
        Command::Shell(args) => args
            .script
            .split([';', '\n', '&', '|', '('])
            .any(|s| runner(s.split_whitespace())),
    }
}

#[derive(Default)]
struct Pipe {
    tail: VecDeque<u8>,
    bytes: u64,
    line: Vec<u8>,
    recent: VecDeque<blake3::Hash>,
    repeats: u64,
}

impl Pipe {
    fn observe(&mut self, data: &[u8]) -> bool {
        self.bytes = self.bytes.saturating_add(data.len() as u64);
        let skip = data.len().saturating_sub(TAIL);
        self.tail
            .drain(..(self.tail.len() + data.len() - skip).saturating_sub(TAIL));
        self.tail.extend(&data[skip..]);
        let mut changed = false;
        for &byte in data {
            if !matches!(byte, b'\r' | b'\n') {
                self.line.push(byte);
                if self.line.len() < TAIL {
                    continue;
                }
            }
            if self.line.is_empty() {
                continue;
            }
            let hash = blake3::hash(&self.line);
            if self.recent.contains(&hash) {
                self.repeats += 1;
            } else {
                if self.recent.len() == 32 {
                    self.recent.pop_front();
                }
                self.recent.push_back(hash);
                changed = true;
            }
            self.line.clear();
        }
        changed
    }
}

/// A single session subscription. Dropping its receiver disarms the matcher.
struct Monitor {
    needle: String,
    matched: tokio::sync::watch::Sender<Option<&'static str>>,
}

impl Monitor {
    fn observe(&self, stream: usize, pipe: &mut Pipe, data: &[u8]) -> bool {
        if self.matched.is_closed() {
            return true;
        }
        // Search before tail eviction, including matches split across reads.
        let needle = self.needle.as_bytes();
        let tail = pipe.tail.make_contiguous();
        let overlap = needle.len() - 1;
        let boundary = [
            &tail[tail.len().saturating_sub(overlap)..],
            &data[..data.len().min(overlap)],
        ]
        .concat();
        let finder = memchr::memmem::Finder::new(needle);
        if finder.find(data).is_some() || finder.find(&boundary).is_some() {
            self.matched
                .send_replace(Some(["stdout", "stderr"][stream]));
            return true;
        }
        false
    }
}

struct State {
    monitor: Option<Monitor>,
    started: Option<Instant>,
    activity: Instant,
    change: Instant,
    streams: [Pipe; 2],
    reason: Option<&'static str>,
    id: Option<usize>,
}

#[derive(Clone)]
pub(crate) struct Output {
    state: Arc<Mutex<State>>,
    policy: Policy,
}

impl Output {
    pub(crate) fn new(test: bool) -> Self {
        let now = Instant::now();
        Self {
            policy: Policy::new(test),
            state: Arc::new(Mutex::new(State {
                monitor: None,
                started: None,
                activity: now,
                change: now,
                streams: Default::default(),
                reason: None,
                id: None,
            })),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub(crate) fn bind(&self, id: usize) {
        self.lock().id = Some(id);
    }
    pub(crate) fn age(&self) -> Duration {
        self.lock().activity.elapsed()
    }

    /// Inspect both retained tails and subscribe under the same lock as writes.
    pub(crate) fn monitor(
        &self,
        needle: String,
    ) -> tokio::sync::watch::Receiver<Option<&'static str>> {
        debug_assert!((1..=TAIL).contains(&needle.len()));
        let mut state = self.lock();
        let (matched, receiver) = tokio::sync::watch::channel(None);
        for (stream, pipe) in state.streams.iter_mut().enumerate() {
            if memchr::memmem::find(pipe.tail.make_contiguous(), needle.as_bytes()).is_some() {
                matched.send_replace(Some(["stdout", "stderr"][stream]));
                return receiver;
            }
        }
        state.monitor = Some(Monitor { needle, matched });
        receiver
    }

    pub(crate) fn observe(&self, stream: usize, data: &[u8]) {
        let mut state = self.lock();
        if let Some(monitor) = state.monitor.take()
            && !monitor.observe(stream, &mut state.streams[stream], data)
        {
            state.monitor = Some(monitor);
        }
        state.activity = Instant::now();
        if state.streams[stream].observe(data) {
            state.change = state.activity;
        }
    }

    pub(crate) fn summary(&self, tail: bool) -> Value {
        let state = self.lock();
        let mut summary = json!({"process_id":state.id, "bytes":state.streams.each_ref().map(|p|p.bytes),
            "repeated_lines":state.streams.iter().map(|s|s.repeats).sum::<u64>(),
            "unchanged_s":state.change.elapsed().as_secs(), "silent_s":state.activity.elapsed().as_secs(),
            "timeout_s":self.policy.total.as_secs(),"idle_limit_s":self.policy.unchanged.map(|d| d.as_secs()),
            "started":state.started.is_some()});
        if tail {
            for (name, pipe) in ["stdout_tail", "stderr_tail"]
                .into_iter()
                .zip(&state.streams)
            {
                let bytes = pipe.tail.iter().copied().collect::<Vec<_>>();
                summary[name] = json!(String::from_utf8_lossy(&bytes));
            }
        }
        summary
    }

    pub(crate) fn reason(&self) -> Option<&'static str> {
        self.lock().reason
    }

    pub(crate) fn annotate(&self, mut result: Value) -> Value {
        if result["stdout"]["truncated"] == true || result["stderr"]["truncated"] == true {
            let state = self.lock();
            for (name, pipe) in ["stdout", "stderr"].into_iter().zip(&state.streams) {
                if result[name]["truncated"] == true {
                    let bytes = pipe.tail.iter().copied().collect::<Vec<_>>();
                    result[name]["tail"] = json!(String::from_utf8_lossy(&bytes));
                }
            }
        }
        if result["status"] == "timed_out"
            && let Some(reason) = self.reason()
        {
            result["timeout_reason"] = json!(reason);
            result["progress"] = self.summary(true);
            result["next"] = json!(
                "Inspect the last test or dependency and retained diagnostics. Check effects before retrying; isolate the slow case instead of repeating the entire run."
            );
        }
        result
    }

    pub(crate) async fn deadline(&self) -> &'static str {
        let start = Instant::now();
        {
            let mut state = self.lock();
            state.started = Some(start);
            state.activity = start;
            state.change = start;
        }
        let end = start + self.policy.total;
        loop {
            let idle = self
                .policy
                .unchanged
                .map(|limit| self.lock().change + limit);
            tokio::time::sleep_until(idle.map_or(end, |t| t.min(end))).await;
            let mut state = self.lock();
            let reason = if Instant::now() >= end {
                "wall_clock"
            } else if self
                .policy
                .unchanged
                .is_some_and(|limit| state.change.elapsed() >= limit)
            {
                "unchanged_output"
            } else {
                continue;
            };
            state.reason = Some(reason);
            agentor_diagnostics::warn!(
                event = "command_deadline",
                reason,
                process_id = state.id,
                elapsed_s = start.elapsed().as_secs()
            );
            return reason;
        }
    }

    pub(crate) async fn run(
        &self,
        request: ExecRequest,
        cancel: CancellationToken,
        mirrors: Option<(&mut OutputMirror<'_>, &mut OutputMirror<'_>)>,
    ) -> Result<ExecOutcome, LocalExecError> {
        let (stdout, stderr) = mirrors.unzip();
        let mut out = Writer {
            target: stdout,
            output: self,
            stream: 0,
        };
        let mut err = Writer {
            target: stderr,
            output: self,
            stream: 1,
        };
        let mut a = OutputMirror {
            writer: &mut out,
            error: None,
        };
        let mut b = OutputMirror {
            writer: &mut err,
            error: None,
        };
        let token = cancel.child_token();
        let run = exec_with_output(request, token.clone(), Some((&mut a, &mut b)));
        tokio::pin!(run);
        tokio::select! {
            biased;
            result = &mut run => result,
            () = cancel.cancelled() => run.await,
            _ = self.deadline() => {
                token.cancel();
                let mut result = run.await?;
                if result.termination == ExecTermination::Cancelled {result.termination = ExecTermination::TimedOut;}
                else { self.lock().reason = None; }
                Ok(result)
            }
        }
    }
}

/// Keep observing even when the independent diagnostic spool fails.
struct Writer<'a, 'b> {
    target: Option<&'a mut OutputMirror<'b>>,
    output: &'a Output,
    stream: usize,
}

impl AsyncWrite for Writer<'_, '_> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        data: &[u8],
    ) -> Poll<io::Result<usize>> {
        let mut count = data.len();
        if let Some(target) = &mut self.target
            && target.error.is_none()
        {
            match std::task::ready!(Pin::new(&mut *target.writer).poll_write(cx, data)) {
                Ok(0) => target.error = Some(io::ErrorKind::WriteZero.into()),
                Ok(written) => count = written,
                Err(e) => target.error = Some(e),
            }
        }
        self.output.observe(self.stream, &data[..count]);
        Poll::Ready(Ok(count))
    }
    // The owner flushes and seals the spool after both pipes are drained.
    fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }
    fn poll_shutdown(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::AsyncWriteExt;

    #[tokio::test(start_paused = true)]
    async fn watchdog_repeats_do_not_postpone_idle_but_new_results_do() {
        let mut output = Output::new(true);
        output.policy = Policy {
            total: Duration::from_secs(60),
            unchanged: Some(Duration::from_secs(10)),
        };
        let mut writer = Writer {
            target: None,
            output: &output,
            stream: 0,
        };
        let deadline = output.deadline();
        tokio::pin!(deadline);
        assert!(futures_util::poll!(&mut deadline).is_pending());
        for line in [
            "test a ... ok\n",
            "test b ... ok\n",
            "test a ... ok\n",
            "test b ... ok\n",
        ] {
            tokio::time::advance(Duration::from_secs(4)).await;
            writer.write_all(line.as_bytes()).await.unwrap();
            assert!(futures_util::poll!(&mut deadline).is_pending());
        }
        let summary = output.summary(false);
        assert_eq!(summary["repeated_lines"], 2);
        assert_eq!(summary["unchanged_s"], 8);
        assert!(!summary.to_string().contains("test b"));
        assert!(
            output.summary(true)["stdout_tail"]
                .as_str()
                .unwrap()
                .contains("test b")
        );
        tokio::time::advance(Duration::from_secs(2)).await;
        assert_eq!(deadline.await, "unchanged_output");
    }

    #[tokio::test(start_paused = true)]
    async fn watchdog_distinct_output_cannot_extend_wall_clock() {
        let mut output = Output::new(true);
        output.policy = Policy {
            total: Duration::from_secs(12),
            unchanged: Some(Duration::from_secs(5)),
        };
        let mut writer = Writer {
            target: None,
            output: &output,
            stream: 1,
        };
        let deadline = output.deadline();
        tokio::pin!(deadline);
        for i in 0..4 {
            assert!(futures_util::poll!(&mut deadline).is_pending());
            writer
                .write_all(format!("case {i}\n").as_bytes())
                .await
                .unwrap();
            tokio::time::advance(Duration::from_secs(3)).await;
        }
        assert_eq!(deadline.await, "wall_clock");
        assert_eq!(
            output.annotate(json!({"status":"timed_out"}))["timeout_reason"],
            "wall_clock"
        );
    }

    #[test]
    fn watchdog_test_policy_recognizes_archive_launches() {
        use agentor_tools::builtin::commands::Command;
        for (script, expected) in [
            ("cargo test --workspace --locked >/tmp/log 2>&1", true),
            (
                "set -e; cargo fmt && cargo lint && cargo +stable test -p agentor",
                true,
            ),
            ("python -m pytest -q", true),
            ("git diff -- tests", false),
            ("echo cargo test", false),
        ] {
            let command = Command::parse("shell", json!({"script":script})).unwrap();
            assert_eq!(is_test(&command), expected, "{script}");
        }
    }

    #[cfg(any(unix, windows))]
    #[tokio::test]
    async fn watchdog_timeout_awaits_real_tree_cleanup_and_retains_output() {
        let mut output = Output::new(true);
        output.policy = Policy {
            total: Duration::from_secs(3),
            unchanged: Some(Duration::from_secs(2)),
        };
        #[cfg(windows)]
        let (program, args) = (
            std::path::PathBuf::from(std::env::var_os("SystemRoot").unwrap())
                .join("System32/WindowsPowerShell/v1.0/powershell.exe"),
            vec![
                "-NoProfile",
                "-NonInteractive",
                "-Command",
                "Write-Output marker; Start-Sleep 60",
            ],
        );
        #[cfg(unix)]
        let (program, args) = (
            std::path::PathBuf::from("/bin/sh"),
            vec!["-c", "echo marker; sleep 60"],
        );
        let result = tokio::time::timeout(
            Duration::from_secs(12),
            output.run(
                ExecRequest {
                    program,
                    args: args.into_iter().map(Into::into).collect(),
                    current_dir: None,
                    timeout: None,
                    output_limit: 2,
                },
                CancellationToken::new(),
                None,
            ),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(result.termination, ExecTermination::TimedOut);
        assert!(result.stdout.truncated);
        assert!(
            output.summary(true)["stdout_tail"]
                .as_str()
                .unwrap()
                .contains("marker")
        );
    }
}
