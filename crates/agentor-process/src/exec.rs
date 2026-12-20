use std::{ffi::OsString, io, path::PathBuf, process::ExitStatus, time::Duration};

use thiserror::Error;
use tokio::io::AsyncWrite;
use tokio_util::sync::CancellationToken;

#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
mod local;

/// Run a trusted, preconfigured command synchronously with null stdin and the same
/// process-tree cleanup as [`exec`]. The caller controls executable lookup and environment.
/// Returns `None` on stdout overflow (stopping the tree), retains only the stderr prefix,
/// and reports cancellation as `Interrupted`. Incomplete stdout is never accepted.
pub fn bounded_output(
    command: std::process::Command,
    stdout_limit: usize,
    stderr_limit: usize,
    cancellation: &CancellationToken,
) -> io::Result<Option<std::process::Output>> {
    Ok(
        capture_output(command, (0, stdout_limit), stderr_limit, true, cancellation)?
            .map(|(output, _)| output),
    )
}

/// Retains only a window of stdout while draining and checking the entire process.
/// The boolean indicates whether stdout continued beyond the window. Bytes before
/// `stdout_offset` are discarded; stderr retains only its bounded prefix.
pub fn windowed_output(
    command: std::process::Command,
    stdout_offset: u64,
    stdout_limit: usize,
    stderr_limit: usize,
    cancellation: &CancellationToken,
) -> io::Result<(std::process::Output, bool)> {
    capture_output(
        command,
        (stdout_offset, stdout_limit),
        stderr_limit,
        false,
        cancellation,
    )?
    .ok_or_else(|| io::Error::other("missing windowed process output"))
}

fn capture_output(
    command: std::process::Command,
    stdout_window: (u64, usize),
    stderr_limit: usize,
    stop_on_overflow: bool,
    cancellation: &CancellationToken,
) -> io::Result<Option<(std::process::Output, bool)>> {
    #[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
    {
        let _ = (
            command,
            stdout_window,
            stderr_limit,
            stop_on_overflow,
            cancellation,
        );
        Err(io::ErrorKind::Unsupported.into())
    }
    #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
    {
        // A synchronous caller may already be inside a Tokio runtime. Drive the
        // pipes independently, including when the caller's blocking pool is full.
        let stop = cancellation.child_token();
        let result = std::thread::Builder::new()
            .spawn(move || {
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()?;
                let result = runtime.block_on(local::supervise(
                    command.into(),
                    stop,
                    None,
                    stdout_window,
                    stderr_limit,
                    stop_on_overflow,
                    None,
                ));
                runtime.shutdown_background();
                result.map_err(|error| match error {
                    LocalExecError::Spawn(source)
                    | LocalExecError::Stdout(source)
                    | LocalExecError::Stderr(source)
                    | LocalExecError::Terminate(source)
                    | LocalExecError::Wait(source) => source,
                    LocalExecError::CleanupTimeout => io::ErrorKind::TimedOut.into(),
                    other => io::Error::other(other),
                })
            })?
            .join()
            .map_err(|_| io::Error::other("process supervisor panicked"))??;
        if stop_on_overflow && result.stdout.truncated {
            return Ok(None);
        }
        if result.termination == ExecTermination::Cancelled {
            return Err(io::ErrorKind::Interrupted.into());
        }
        if !result.stdout.reached_eof || !result.stderr.reached_eof {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "process pipes remained open",
            ));
        }
        Ok(Some((
            std::process::Output {
                status: result
                    .status
                    .ok_or_else(|| io::Error::other("missing process status"))?,
                stdout: result.stdout.bytes,
                stderr: result.stderr.bytes,
            },
            result.stdout.truncated,
        )))
    }
}

/// Параметры одного прямого запуска.
#[derive(Debug, Clone)]
pub struct ExecRequest {
    /// Абсолютный путь. На Windows требуется расширение `.exe` без учёта регистра.
    pub program: PathBuf,
    /// Аргументы после имени программы, в заданном порядке, включая пустые и не-UTF-8 строки.
    pub args: Vec<OsString>,
    /// Абсолютный рабочий каталог; при `None` наследуется текущий каталог приложения.
    pub current_dir: Option<PathBuf>,
    /// Время до запроса остановки, включая запуск. У завершения есть отдельный срок.
    /// `None` leaves termination to the process and the cancellation token.
    pub timeout: Option<Duration>,
    /// Лимит первых байтов отдельно для каждого потока. При нуле потоки всё равно читаются.
    pub output_limit: usize,
}

/// Захваченные байты одного потока без предположений о кодировке.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct CapturedOutput {
    pub bytes: Vec<u8>,
    /// Как минимум один прочитанный байт отброшен из-за лимита.
    pub truncated: bool,
    /// Чтение достигло EOF. Ложно до запуска или при истечении срока дочитывания.
    pub reached_eof: bool,
}

/// Событие, запустившее завершение. При `Exited` возможны ненулевой код или выход по сигналу.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExecTermination {
    Exited,
    Cancelled,
    TimedOut,
}

#[derive(Debug)]
pub struct ExecOutcome {
    pub termination: ExecTermination,
    /// Фактический статус лидера; `None` при отмене или таймауте до запуска.
    pub status: Option<ExitStatus>,
    pub stdout: CapturedOutput,
    pub stderr: CapturedOutput,
    pub elapsed: Duration,
}

#[derive(Debug, Error)]
pub enum LocalExecError {
    #[error("local Exec is supported on Windows, Linux and macOS")]
    UnsupportedPlatform,
    #[error("local Exec requires an absolute executable path (a .exe file on Windows)")]
    InvalidProgram,
    #[error("local Exec requires an absolute working directory when specified")]
    InvalidWorkingDirectory,
    #[error("local Exec requires a Tokio runtime")]
    MissingRuntime,
    #[error("failed to spawn local process or configure its standard streams")]
    Spawn(#[source] io::Error),
    #[error("failed to read local process stdout")]
    Stdout(#[source] io::Error),
    #[error("failed to read local process stderr")]
    Stderr(#[source] io::Error),
    #[error("failed to terminate local process group or job")]
    Terminate(#[source] io::Error),
    #[error("failed to wait for local process")]
    Wait(#[source] io::Error),
    #[error("local process did not finish within the cleanup deadline")]
    CleanupTimeout,
}

/// Запускает программу напрямую, с выключенным stdin и независимым чтением stdout и stderr.
/// Загрузкой программы (включая shebang на Unix) управляет ОС. Windows передаёт командную строку;
/// точные границы аргументов сохраняются для программ со стандартными правилами её разбора.
/// Абсолютный путь не фиксирует идентичность файла: ОС разрешает путь в момент запуска.
///
/// Даже при обычном выходе лидера backend останавливает всю область исполнения. На Windows
/// лидер назначается в Job Object до возобновления начального потока; ожидание подтверждает,
/// что Job Object пуст. Если назначение невозможно, например из-за ограничений родительского
/// Job Object, запуск возвращает ошибку. На Linux и macOS backend посылает `SIGKILL` новой
/// группе, пока статус лидера не собран и его PID не может быть переиспользован. Ожидается лидер;
/// потомки, покинувшие группу, могут остаться живы. На Unix сбором статуса лидера должен владеть
/// этот backend: автоматический сбор через `SIGCHLD` или конкурирующий `waitpid` не поддерживаются.
///
/// После запуска уже обнаруженный выход имеет приоритет над одновременной отменой и таймаутом;
/// отмена имеет приоритет над таймаутом. Если запрос поступил во время синхронного запуска ОС,
/// программа может успеть стартовать. Завершение начнётся после возврата управления. При удалении
/// future backend пытается остановить процесс, но не ожидает его выхода. Чтобы дождаться итога,
/// отмените через токен и продолжайте ожидание. После запроса остановки ожидание и дочитывание
/// потоков выполняются одновременно до двух секунд. Если писатель пережил область исполнения,
/// захват потока может быть неполным (`reached_eof == false`).
///
/// # Panics
///
/// Активный Tokio runtime должен поддерживать I/O и таймеры.
pub async fn exec(
    request: ExecRequest,
    cancellation: CancellationToken,
) -> Result<ExecOutcome, LocalExecError> {
    exec_with_output(request, cancellation, None).await
}

/// Optional mirrors of the command pipes, independent of the in-memory previews.
/// Failure to save a diagnostic must not change the process exit status.
pub struct OutputMirror<'a> {
    pub writer: &'a mut (dyn AsyncWrite + Unpin + Send),
    pub error: Option<io::Error>,
}

/// Runs the same lifecycle as `exec`, writing drained bytes to the supplied mirrors.
pub async fn exec_with_output(
    request: ExecRequest,
    cancellation: CancellationToken,
    mirrors: Option<(&mut OutputMirror<'_>, &mut OutputMirror<'_>)>,
) -> Result<ExecOutcome, LocalExecError> {
    let started = std::time::Instant::now();
    agentor_diagnostics::info!(event = "process_started", program = %request.program.display(), current_dir = ?request.current_dir, arg_count = request.args.len(), timeout_ms = ?request.timeout.map(|timeout| timeout.as_millis() as u64), output_limit = request.output_limit);
    #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
    let result = local::run(request, cancellation, mirrors).await;

    #[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
    let result = {
        let _ = (cancellation, mirrors);
        Err::<ExecOutcome, _>(LocalExecError::UnsupportedPlatform)
    };
    let elapsed_ms = started.elapsed().as_millis() as u64;
    match &result {
        Ok(outcome) => {
            agentor_diagnostics::info!(event = "process_finished", termination = ?outcome.termination, status = ?outcome.status, elapsed_ms, stdout_bytes = outcome.stdout.bytes.len(), stderr_bytes = outcome.stderr.bytes.len(), stdout_truncated = outcome.stdout.truncated, stderr_truncated = outcome.stderr.truncated, stdout_eof = outcome.stdout.reached_eof, stderr_eof = outcome.stderr.reached_eof)
        }
        Err(error) => {
            agentor_diagnostics::warn!(event = "process_failed", error = %error, elapsed_ms)
        }
    }
    result
}
