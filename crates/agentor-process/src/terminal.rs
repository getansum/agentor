use std::{collections::VecDeque, path::Path, sync::Mutex, time::Duration};

use stitch_pty::{PtySession, Winsize};
use thiserror::Error;

use crate::{CancellationToken, ExecTermination};

const TAIL_LIMIT: usize = 64 * 1024;
const DRAIN_DEADLINE: Duration = Duration::from_secs(2);

#[derive(Debug, Error)]
pub enum TerminalError {
    #[error("terminal requires an absolute executable path (.exe on Windows)")]
    InvalidProgram,
    #[cfg(windows)]
    #[error("cmd.exe requires a working directory that can be represented as a regular drive path")]
    UnsupportedCommandDirectory,
    #[error("terminal operation failed")]
    Backend,
    #[error("terminal output is unavailable")]
    Unavailable,
}

pub struct TerminalOutput {
    pub bytes: Vec<u8>,
    pub truncated: bool,
}

pub struct Terminal {
    session: PtySession,
    tail: Mutex<(VecDeque<u8>, bool)>,
}

impl Terminal {
    pub async fn spawn(
        program: &Path,
        args: &[String],
        root: &Path,
    ) -> Result<Self, TerminalError> {
        Self::spawn_inner(program, args, root, None).await
    }

    /// Spawn with an explicit, complete child environment rather than inheriting it.
    pub async fn spawn_with_env(
        program: &Path,
        args: &[String],
        root: &Path,
        env: &[(String, String)],
    ) -> Result<Self, TerminalError> {
        Self::spawn_inner(program, args, root, Some(env)).await
    }

    async fn spawn_inner(
        program: &Path,
        args: &[String],
        root: &Path,
        env: Option<&[(String, String)]>,
    ) -> Result<Self, TerminalError> {
        if !program.is_absolute()
            || cfg!(windows)
                && !program
                    .extension()
                    .is_some_and(|extension| extension.eq_ignore_ascii_case("exe"))
        {
            return Err(TerminalError::InvalidProgram);
        }
        #[cfg(windows)]
        let normalized_program;
        #[cfg(windows)]
        let (program, root) = if program
            .file_name()
            .is_some_and(|name| name.eq_ignore_ascii_case("cmd.exe"))
        {
            use std::path::{Component, Prefix};

            // Keep canonical paths for workspace checks. cmd.exe can silently
            // fall back to the Windows directory if given a verbatim path.
            let root = dunce::simplified(root);
            if !matches!(root.components().next(), Some(Component::Prefix(prefix)) if matches!(prefix.kind(), Prefix::Disk(_)))
            {
                return Err(TerminalError::UnsupportedCommandDirectory);
            }
            // The executable is the first token of the Windows command line.
            // cmd.exe can treat forward slashes in that token as switches.
            normalized_program =
                std::path::absolute(program).map_err(|_| TerminalError::InvalidProgram)?;
            (dunce::simplified(&normalized_program), root)
        } else {
            (program, root)
        };
        let size = Some(Winsize::new(24, 80, 0, 0));
        let session = match env {
            Some(env) => {
                PtySession::spawn_path_with_env(program, args, env, size, Some(root)).await
            }
            None => PtySession::spawn_path(program, args, size, Some(root)).await,
        }
        .map_err(|_| TerminalError::Backend)?;
        Ok(Self {
            session,
            tail: Mutex::default(),
        })
    }

    /// Drains output until the leader exits or cancellation arrives.
    pub async fn run(
        &self,
        cancellation: CancellationToken,
    ) -> Result<(ExecTermination, Option<u32>), TerminalError> {
        self.run_observed(cancellation, |_| {}).await
    }

    /// Notify a nonblocking observer as bytes arrive, independently of the
    /// retained tail. The callback must not block the terminal reader.
    pub async fn run_observed(
        &self,
        cancellation: CancellationToken,
        mut observe: impl FnMut(&[u8]) + Send,
    ) -> Result<(ExecTermination, Option<u32>), TerminalError> {
        let (reason, mut exit) = {
            let leader = self.session.wait();
            tokio::pin!(leader);
            tokio::select! {
                biased;
                () = cancellation.cancelled() => (ExecTermination::Cancelled, None),
                status = &mut leader => (ExecTermination::Exited, status.map(|status| status.exit_code())),
                () = self.drain(&mut observe) => {
                    tokio::select! {
                        () = cancellation.cancelled() => (ExecTermination::Cancelled, None),
                        status = &mut leader => (ExecTermination::Exited, status.map(|status| status.exit_code())),
                    }
                }
            }
        };
        if reason != ExecTermination::Exited {
            self.session
                .terminate(DRAIN_DEADLINE)
                .await
                .map_err(|_| TerminalError::Backend)?;
            exit = tokio::time::timeout(DRAIN_DEADLINE, self.session.wait())
                .await
                .ok()
                .flatten()
                .map(|status| status.exit_code());
        }
        let _result = tokio::time::timeout(
            DRAIN_DEADLINE,
            self.session
                .drain_output(DRAIN_DEADLINE, |chunk| self.append(chunk)),
        )
        .await;
        #[cfg(windows)]
        // ConPTY teardown may block; stitch-pty drains and closes it on
        // the blocking pool rather than on the async runtime thread.
        self.session
            .close()
            .await
            .map_err(|_| TerminalError::Backend)?;
        // A PTY combines stdout and stderr; retain only the existing bounded tail.
        agentor_diagnostics::capture(agentor_diagnostics::ArtifactKind::Stdout, || {
            self.output().map(|tail| tail.bytes).unwrap_or_default()
        });
        Ok((reason, exit))
    }

    async fn drain(&self, observe: &mut (impl FnMut(&[u8]) + Send)) {
        let mut buffer = [0; 4096];
        while let Ok(size) = self.session.read(&mut buffer).await {
            if size == 0 {
                break;
            }
            self.append(&buffer[..size]);
            observe(&buffer[..size]);
            tokio::task::yield_now().await;
        }
    }

    fn append(&self, bytes: &[u8]) {
        if let Ok(mut tail) = self.tail.lock() {
            tail.0.extend(bytes);
            let excess = tail.0.len().saturating_sub(TAIL_LIMIT);
            if excess > 0 {
                tail.0.drain(..excess);
                tail.1 = true;
            }
        }
    }

    pub fn output(&self) -> Result<TerminalOutput, TerminalError> {
        let tail = self.tail.lock().map_err(|_| TerminalError::Unavailable)?;
        Ok(TerminalOutput {
            bytes: tail.0.iter().copied().collect(),
            truncated: tail.1,
        })
    }

    pub async fn write(&self, text: &str) -> Result<(), TerminalError> {
        tokio::time::timeout(DRAIN_DEADLINE, self.session.write_all(text.as_bytes()))
            .await
            .map_err(|_| TerminalError::Backend)?
            .map_err(|_| TerminalError::Backend)
    }

    pub fn resize(&self, rows: u16, columns: u16) -> Result<(), TerminalError> {
        self.session
            .resize(rows, columns)
            .map_err(|_| TerminalError::Backend)
    }
}
