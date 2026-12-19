#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
fn main() {}

#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
fn main() -> Result<(), Box<dyn std::error::Error>> {
    tests::main()
}

#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
mod tests {
    use std::{
        env,
        ffi::{OsStr, OsString},
        fs,
        io::{self, Read, Write},
        path::{Path, PathBuf},
        process::{self, Command},
        thread,
        time::{Duration, Instant},
    };

    use agentor_process::{
        CancellationToken, ExecRequest, ExecTermination, LocalExecError, bounded_output, exec,
    };
    use tokio::time::{sleep, timeout};

    type Result<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;
    const DESCENDANT_FALLBACK: Duration = Duration::from_secs(15);

    pub(super) fn main() -> Result {
        let mut args = env::args_os().skip(1);
        if let Some(mode) = args.next() {
            return fixture(&mode, args);
        }

        // A single blocking worker catches designs that need one worker per pipe on Windows.
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .max_blocking_threads(1)
            .build()?
            .block_on(timeout_tests())
    }

    async fn timeout_tests() -> Result {
        timeout(Duration::from_secs(25), async {
            exit_without_descendants().await?;
            arguments_stdin_and_limits().await?;
            before_spawn_and_errors().await?;
            process_tree("cancel-tree", ExecTermination::Cancelled).await?;
            process_tree("cancel-tree", ExecTermination::TimedOut).await?;
            process_tree("exit-tree", ExecTermination::Exited).await?;
            drop_running_tree().await?;
            bounded_tree("exit-tree", false).await?;
            bounded_tree("cancel-tree", true).await?;
            bounded_tree("cancel-tree", false).await?;
            #[cfg(unix)]
            {
                escaped_pipe().await?;
                bounded_tree("exit-with-escaped-pipe", false).await?;
            }
            Ok::<(), Box<dyn std::error::Error>>(())
        })
        .await??;
        Ok(())
    }

    fn request(mode: &str) -> Result<ExecRequest> {
        Ok(ExecRequest {
            program: env::current_exe()?,
            args: vec![mode.into()],
            current_dir: None,
            output_limit: 23,
            timeout: None,
        })
    }

    fn literal_args() -> Vec<OsString> {
        let args = [
            "",
            "a b",
            "\"quoted\"",
            "quote\\\"x",
            "path with \\",
            "$HOME; & | > *",
            "файл 日本語",
        ];
        let mut args: Vec<OsString> = args.into_iter().map(Into::into).collect();
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStringExt;
            args.push(OsString::from_vec(vec![b'x', 0xff]));
        }
        #[cfg(windows)]
        {
            use std::os::windows::ffi::OsStringExt;
            args.push(OsString::from_wide(&[b'x'.into(), 0xd800]));
        }
        args
    }

    async fn exit_without_descendants() -> Result {
        // macOS can reject killpg when only the already-exited leader remains.
        let outcome = exec(request("silent-exit")?, CancellationToken::new()).await?;
        assert_eq!(outcome.termination, ExecTermination::Exited);
        assert_eq!(outcome.status.and_then(|status| status.code()), Some(0));
        assert!(outcome.stdout.bytes.is_empty() && outcome.stderr.bytes.is_empty());
        assert!(outcome.stdout.reached_eof && outcome.stderr.reached_eof);
        Ok(())
    }

    async fn arguments_stdin_and_limits() -> Result {
        let dir = tempfile::tempdir()?;
        fs::write(dir.path().join("working-dir"), [])?;
        let mut request = request("io")?;
        request.args.extend(literal_args());
        request.current_dir = Some(dir.path().to_owned());
        let outcome = exec(request.clone(), CancellationToken::new()).await?;
        assert_eq!(outcome.termination, ExecTermination::Exited);
        assert_eq!(outcome.status.and_then(|s| s.code()), Some(7));
        assert_eq!(outcome.stdout.bytes, vec![0xa0; 23]);
        assert_eq!(outcome.stderr.bytes, vec![0x80; 23]);
        assert!(outcome.stdout.truncated && outcome.stderr.truncated);
        assert!(outcome.stdout.reached_eof && outcome.stderr.reached_eof);

        request.output_limit = 0;
        let outcome = exec(request, CancellationToken::new()).await?;
        assert_eq!(outcome.status.and_then(|s| s.code()), Some(7));
        assert!(outcome.stdout.bytes.is_empty() && outcome.stderr.bytes.is_empty());
        assert!(outcome.stdout.truncated && outcome.stderr.truncated);
        assert!(outcome.stdout.reached_eof && outcome.stderr.reached_eof);
        Ok(())
    }

    async fn before_spawn_and_errors() -> Result {
        let dir = tempfile::tempdir()?;
        let mut request = request("never-spawn")?;
        request.program = dir.path().join("missing.exe");
        let token = CancellationToken::new();
        token.cancel();
        let outcome = exec(request.clone(), token).await?;
        assert_eq!(outcome.termination, ExecTermination::Cancelled);
        assert!(outcome.status.is_none());
        request.timeout = Some(Duration::ZERO);
        let outcome = exec(request.clone(), CancellationToken::new()).await?;
        assert_eq!(outcome.termination, ExecTermination::TimedOut);
        assert!(outcome.status.is_none());
        request.timeout = Some(Duration::from_secs(5));
        assert!(matches!(
            exec(request.clone(), CancellationToken::new()).await,
            Err(LocalExecError::Spawn(_))
        ));
        request.program = PathBuf::from("relative.exe");
        assert!(matches!(
            exec(request.clone(), CancellationToken::new()).await,
            Err(LocalExecError::InvalidProgram)
        ));
        #[cfg(windows)]
        {
            request.program = dir.path().join("no-shell.cmd");
            assert!(matches!(
                exec(request, CancellationToken::new()).await,
                Err(LocalExecError::InvalidProgram)
            ));
        }
        Ok(())
    }

    async fn process_tree(mode: &str, expected: ExecTermination) -> Result {
        let dir = tempfile::tempdir()?;
        let ready = dir.path().join("descendant-ready");
        let mut request = request(mode)?;
        request.args.push(ready.clone().into_os_string());
        if expected == ExecTermination::TimedOut {
            request.timeout = Some(Duration::from_secs(2));
        }
        let cancellation = CancellationToken::new();
        let trigger = async {
            if expected == ExecTermination::Cancelled {
                timeout(Duration::from_secs(5), async {
                    while !ready.exists() {
                        sleep(Duration::from_millis(10)).await;
                    }
                })
                .await?;
                cancellation.cancel();
            }
            Ok::<(), tokio::time::error::Elapsed>(())
        };
        let (outcome, trigger) = tokio::join!(exec(request, cancellation.clone()), trigger);
        trigger?;
        let outcome = outcome?;
        assert!(ready.exists(), "descendant must start before termination");
        assert_eq!(outcome.termination, expected);
        assert_eq!(
            outcome.status.is_some_and(|status| status.success()),
            expected == ExecTermination::Exited
        );
        assert_eq!(outcome.stdout.bytes, b"descendant\n");
        assert_eq!(outcome.stderr.bytes, b"descendant\n");
        assert!(outcome.stdout.reached_eof && outcome.stderr.reached_eof);
        assert!(!outcome.stdout.truncated && !outcome.stderr.truncated);
        Ok(())
    }

    async fn bounded_tree(mode: &str, cancel: bool) -> Result {
        let dir = tempfile::tempdir()?;
        let ready = dir.path().join("descendant-ready");
        let mut command = Command::new(env::current_exe()?);
        command.arg(mode).arg(&ready);
        let token = CancellationToken::new();
        let worker_token = token.clone();
        let overflow = mode == "cancel-tree" && !cancel;
        let limit = if overflow { 3 } else { 11 };
        let started = Instant::now();
        let worker =
            tokio::task::spawn_blocking(move || bounded_output(command, limit, 4, &worker_token));
        if cancel {
            while !ready.exists() {
                sleep(Duration::from_millis(10)).await;
            }
            token.cancel();
        }
        let result = timeout(Duration::from_secs(5), worker).await??;
        assert!(started.elapsed() < DESCENDANT_FALLBACK);
        assert_eq!(token.is_cancelled(), cancel);
        if cancel {
            assert!(matches!(result, Err(e) if e.kind() == io::ErrorKind::Interrupted));
        } else if overflow {
            assert!(result?.is_none());
        } else if mode == "exit-with-escaped-pipe" {
            assert!(matches!(result, Err(e) if e.kind() == io::ErrorKind::TimedOut));
            return Ok(());
        } else {
            let output = result?.ok_or("unexpected overflow")?;
            assert!(output.status.success());
            assert_eq!(output.stdout, b"descendant\n");
            assert_eq!(output.stderr, b"desc");
        }
        // Closing the pipe alone must not be enough to pass: even a sleeping
        // descendant should have been stopped before its natural exit.
        let lock = fs::File::open(ready.with_extension("descendant"))?;
        timeout(Duration::from_secs(2), async {
            loop {
                match lock.try_lock() {
                    Ok(()) => return Ok::<_, io::Error>(()),
                    Err(fs::TryLockError::WouldBlock) => sleep(Duration::from_millis(10)).await,
                    Err(error) => return Err(error.into()),
                }
            }
        })
        .await??;
        Ok(())
    }

    async fn drop_running_tree() -> Result {
        let dir = tempfile::tempdir()?;
        let ready = dir.path().join("descendant-ready");
        let mut request = request("cancel-tree")?;
        request.args.push(ready.clone().into_os_string());
        let started = Instant::now();
        let mut running = Box::pin(exec(request, CancellationToken::new()));
        tokio::select! {
            biased;
            outcome = &mut running => return Err(format!("exec completed before drop: {outcome:?}").into()),
            result = timeout(Duration::from_secs(5), async {
                while !ready.exists() {
                    sleep(Duration::from_millis(10)).await;
                }
            }) => result.map_err(|_| "drop fixture did not become ready")?,
        }

        // Each fixture holds a separate lock until exit. The locks are independent of
        // exec's pipe readers and let us observe cleanup without looking up PIDs.
        let open_lock = |role| {
            fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(ready.with_extension(role))
        };
        let locks = [
            ("leader", open_lock("leader")?),
            ("descendant", open_lock("descendant")?),
        ];
        for (role, lock) in &locks {
            assert!(
                matches!(lock.try_lock(), Err(fs::TryLockError::WouldBlock)),
                "{role} must hold its lock before drop"
            );
        }

        drop(running);

        timeout(Duration::from_secs(5), async {
            for (role, lock) in locks {
                loop {
                    match lock.try_lock() {
                        Ok(()) => break,
                        Err(fs::TryLockError::WouldBlock) => sleep(Duration::from_millis(10)).await,
                        Err(error) => return Err(format!("could not check {role} lock: {error}")),
                    }
                }
            }
            Ok(())
        })
        .await
        .map_err(|_| "drop did not release both fixture locks")??;
        assert!(
            started.elapsed() < DESCENDANT_FALLBACK,
            "fixture could have exited on its own"
        );
        Ok(())
    }

    #[cfg(unix)]
    async fn escaped_pipe() -> Result {
        let dir = tempfile::tempdir()?;
        let mut request = request("exit-with-escaped-pipe")?;
        request
            .args
            .push(dir.path().join("descendant-ready").into_os_string());
        let outcome = exec(request, CancellationToken::new()).await?;
        assert_eq!(outcome.termination, ExecTermination::Exited);
        assert_eq!(outcome.stdout.bytes, b"descendant\n");
        assert!(!outcome.stdout.reached_eof && !outcome.stderr.reached_eof);
        Ok(())
    }

    fn fixture(mode: &OsStr, args: impl Iterator<Item = OsString>) -> Result {
        let args: Vec<_> = args.collect();
        match mode.to_str() {
            Some("silent-exit") => {
                #[cfg(windows)]
                {
                    // SAFETY: GetConsoleWindow takes no arguments and returns a borrowed handle.
                    let window = unsafe { windows::Win32::System::Console::GetConsoleWindow() };
                    assert!(window.0.is_null(), "piped child was attached to a console");
                }
            }
            Some("io") => {
                assert_eq!(args, literal_args());
                assert!(Path::new("working-dir").is_file());
                assert_eq!(io::stdin().read(&mut [0])?, 0);
                for _ in 0..32 {
                    io::stdout().write_all(&[0xa0; 8192])?;
                    io::stderr().write_all(&[0x80; 8192])?;
                }
                io::stdout().flush()?;
                io::stderr().flush()?;
                process::exit(7);
            }
            Some("exit-tree" | "cancel-tree" | "exit-with-escaped-pipe") => {
                let [ready] = args.as_slice() else {
                    return Err("missing fixture marker path".into());
                };
                let _liveness = liveness_lock(ready, "leader")?;
                let escaping = mode == "exit-with-escaped-pipe";
                let mut command = Command::new(env::current_exe()?);
                command
                    .arg(if escaping { "escaped" } else { "descendant" })
                    .arg(ready);
                #[cfg(unix)]
                if escaping {
                    use std::os::unix::process::CommandExt;
                    command.process_group(0);
                }
                let mut child = command.spawn()?;
                let started = Instant::now();
                while !Path::new(ready).exists() {
                    if started.elapsed() > Duration::from_secs(5) {
                        child.kill()?;
                        child.wait()?;
                        return Err("descendant did not become ready".into());
                    }
                    thread::sleep(Duration::from_millis(10));
                }
                if mode == "cancel-tree" {
                    child.wait()?;
                }
                // Other fixture modes deliberately exit first, leaving the writer open.
            }
            Some("descendant" | "escaped") => {
                let [ready] = args.as_slice() else {
                    return Err("missing fixture marker path".into());
                };
                let _liveness = liveness_lock(ready, "descendant")?;
                writeln!(io::stdout(), "descendant")?;
                writeln!(io::stderr(), "descendant")?;
                fs::write(ready, [])?;
                thread::sleep(if mode == "escaped" {
                    Duration::from_secs(4)
                } else {
                    DESCENDANT_FALLBACK
                });
            }
            _ => return Err("unexpected fixture mode".into()),
        }
        Ok(())
    }

    fn liveness_lock(ready: &OsStr, role: &str) -> io::Result<fs::File> {
        let lock = fs::File::create_new(Path::new(ready).with_extension(role))?;
        lock.try_lock().map_err(io::Error::from)?;
        Ok(lock)
    }
}
