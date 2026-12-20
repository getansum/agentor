use std::{io, process::Stdio, time::Duration};

use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWriteExt},
    process::Command,
    time::{Instant, sleep, timeout},
};
use tokio_util::sync::CancellationToken;

use super::{
    CapturedOutput, ExecOutcome, ExecRequest, ExecTermination, LocalExecError, OutputMirror,
};

#[cfg_attr(windows, path = "local/windows.rs")]
#[cfg_attr(unix, path = "local/unix.rs")]
mod platform;

const CLEANUP_TIMEOUT: Duration = Duration::from_secs(2);

pub(super) async fn run(
    request: ExecRequest,
    cancellation: CancellationToken,
    mirrors: Option<(&mut OutputMirror<'_>, &mut OutputMirror<'_>)>,
) -> Result<ExecOutcome, LocalExecError> {
    if !request.program.is_absolute()
        || (cfg!(windows)
            && !request
                .program
                .extension()
                .is_some_and(|extension| extension.eq_ignore_ascii_case("exe")))
    {
        return Err(LocalExecError::InvalidProgram);
    }
    if request
        .current_dir
        .as_ref()
        .is_some_and(|p| !p.is_absolute())
    {
        return Err(LocalExecError::InvalidWorkingDirectory);
    }

    let mut command = Command::new(request.program);
    command.args(request.args);
    if let Some(dir) = request.current_dir {
        command.current_dir(dir);
    }
    supervise(
        command,
        cancellation,
        request.timeout,
        (0, request.output_limit),
        request.output_limit,
        false,
        mirrors,
    )
    .await
}

pub(super) async fn supervise(
    mut command: Command,
    cancellation: CancellationToken,
    time_limit: Option<Duration>,
    stdout_window: (u64, usize),
    stderr_limit: usize,
    stop_on_overflow: bool,
    mirrors: Option<(&mut OutputMirror<'_>, &mut OutputMirror<'_>)>,
) -> Result<ExecOutcome, LocalExecError> {
    let mut outcome = ExecOutcome {
        termination: ExecTermination::Exited,
        status: None,
        stdout: CapturedOutput::default(),
        stderr: CapturedOutput::default(),
        elapsed: Duration::ZERO,
    };
    if cancellation.is_cancelled() {
        outcome.termination = ExecTermination::Cancelled;
        return Ok(outcome);
    }
    if time_limit == Some(Duration::ZERO) {
        outcome.termination = ExecTermination::TimedOut;
        return Ok(outcome);
    }

    tokio::runtime::Handle::try_current().map_err(|_| LocalExecError::MissingRuntime)?;
    let started = Instant::now();
    let deadline = async move {
        match time_limit {
            Some(duration) => sleep(duration).await,
            None => std::future::pending().await,
        }
    };
    tokio::pin!(deadline);
    command.stdin(Stdio::null());
    let (mut child, stdout, stderr) = tokio::select! {
        biased;
        () = cancellation.cancelled() => {
            outcome.termination = ExecTermination::Cancelled;
            outcome.elapsed = started.elapsed();
            return Ok(outcome);
        }
        () = &mut deadline => {
            outcome.termination = ExecTermination::TimedOut;
            outcome.elapsed = started.elapsed();
            return Ok(outcome);
        }
        result = platform::spawn(command) => result.map_err(LocalExecError::Spawn)?,
    };

    let (stdout_mirror, stderr_mirror) = mirrors.map_or((None, None), |(a, b)| (Some(a), Some(b)));
    let (termination, status) = {
        let drain = async {
            tokio::try_join!(
                async {
                    capture(
                        stdout,
                        &mut outcome.stdout,
                        stdout_window,
                        stdout_mirror,
                        stop_on_overflow.then_some(&cancellation),
                    )
                    .await
                    .map_err(LocalExecError::Stdout)
                },
                async {
                    capture(
                        stderr,
                        &mut outcome.stderr,
                        (0, stderr_limit),
                        stderr_mirror,
                        None,
                    )
                    .await
                    .map_err(LocalExecError::Stderr)
                },
            )?;
            Ok(())
        };
        tokio::pin!(drain);

        let mut drained = false;
        let termination = {
            let event = async {
                tokio::select! {
                    biased;
                    result = child.leader_exited() => result.map(|()| ExecTermination::Exited).map_err(LocalExecError::Wait),
                    () = cancellation.cancelled() => Ok(ExecTermination::Cancelled),
                    () = &mut deadline => Ok(ExecTermination::TimedOut),
                }
            };
            tokio::pin!(event);
            tokio::select! {
                result = &mut event => result,
                result = &mut drain => {
                    drained = true;
                    match result {
                        Ok(()) => event.await,
                        Err(error) => Err(error),
                    }
                }
            }
        };

        child.stop().map_err(LocalExecError::Terminate)?;
        let (status, remaining_output) = tokio::join!(
            timeout(CLEANUP_TIMEOUT, child.wait()),
            timeout(CLEANUP_TIMEOUT, async {
                if drained { Ok(()) } else { drain.await }
            }),
        );
        let status = status
            .map_err(|_| LocalExecError::CleanupTimeout)?
            .map_err(LocalExecError::Wait)?;
        // On drain timeout the existing captures still describe what was actually read.
        if let Ok(result) = remaining_output {
            result?;
        }
        (termination?, status)
    };
    outcome.termination = termination;
    outcome.status = Some(status);
    outcome.elapsed = started.elapsed();
    agentor_diagnostics::capture(agentor_diagnostics::ArtifactKind::Stdout, || {
        outcome.stdout.bytes.clone()
    });
    agentor_diagnostics::capture(agentor_diagnostics::ArtifactKind::Stderr, || {
        outcome.stderr.bytes.clone()
    });
    Ok(outcome)
}

async fn capture(
    mut pipe: impl AsyncRead + Unpin,
    output: &mut CapturedOutput,
    (mut skip, limit): (u64, usize),
    mut mirror: Option<&mut OutputMirror<'_>>,
    stop_on_overflow: Option<&CancellationToken>,
) -> io::Result<()> {
    let mut buffer = [0; 8192];
    loop {
        let count = pipe.read(&mut buffer).await?;
        if count == 0 {
            output.reached_eof = true;
            return Ok(());
        }
        let skipped = skip.min(count as u64) as usize;
        skip -= skipped as u64;
        let window = &buffer[skipped..count];
        let retained = window.len().min(limit - output.bytes.len());
        output.bytes.extend_from_slice(&window[..retained]);
        output.truncated |= retained < window.len();
        if output.truncated
            && let Some(stop) = stop_on_overflow
        {
            stop.cancel();
            return Ok(());
        }
        if let Some(mirror) = &mut mirror
            && mirror.error.is_none()
            && let Err(error) = mirror.writer.write_all(&buffer[..count]).await
        {
            mirror.error = Some(error);
        }
        tokio::task::consume_budget().await;
    }
}
