//! Import the user's shell environment before Desktop starts any runtime threads.
//!
//! A fresh process receives the merged environment through exec, so no process-wide
//! environment mutation races with libraries or background threads.
#[cfg(unix)]
mod unix {
    use std::{
        collections::BTreeMap,
        ffi::{OsStr, OsString},
        io::{self, IsTerminal, Read},
        os::unix::{ffi::OsStringExt, process::CommandExt},
        path::Path,
        process::{Command, Stdio},
        thread,
        time::{Duration, Instant},
    };

    const MARKER: &str = "AGENTOR_DESKTOP_SHELL_ENV_READY";
    const FILE_VAR: &str = "AGENTOR_DESKTOP_SHELL_ENV_FILE";
    const LIMIT: u64 = 1024 * 1024;
    const TIMEOUT: Duration = Duration::from_secs(3);

    fn parse(bytes: &[u8]) -> Option<BTreeMap<OsString, OsString>> {
        if !bytes.ends_with(&[0]) {
            return None;
        }
        let mut result = BTreeMap::new();
        for entry in bytes.split(|b| *b == 0).filter(|entry| !entry.is_empty()) {
            let pos = entry.iter().position(|b| *b == b'=')?;
            if pos == 0 {
                return None;
            }
            let key = OsString::from_vec(entry[..pos].to_vec());
            let value = OsString::from_vec(entry[pos + 1..].to_vec());
            result.insert(key, value);
        }
        Some(result)
    }

    // Never import dynamic-loader settings, process-local shell state, or our
    // internal protocol variables from startup scripts.
    fn permitted(key: &OsStr) -> bool {
        let k = key.to_string_lossy();
        !k.starts_with("LD_")
            && !k.starts_with("DYLD_")
            && !k.starts_with("AGENTOR_DESKTOP_SHELL_ENV_")
            && !matches!(
                k.as_ref(),
                "_" | "PWD" | "OLDPWD" | "SHLVL" | "SHELL" | "HOME" | "USER" | "LOGNAME" | "TMPDIR"
            )
    }

    fn collect(shell: &Path, timeout: Duration) -> io::Result<BTreeMap<OsString, OsString>> {
        let file = tempfile::NamedTempFile::new()?;
        let mut child = Command::new(shell)
            .args([
                "-ilc",
                "command /usr/bin/env -0 > \"$AGENTOR_DESKTOP_SHELL_ENV_FILE\"",
            ])
            .env(FILE_VAR, file.path())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()?;
        let start = Instant::now();
        let status = loop {
            if let Some(status) = child.try_wait()? {
                break status;
            }
            if start.elapsed() >= timeout {
                let _ = child.kill();
                let _ = child.wait();
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "shell environment timed out",
                ));
            }
            thread::sleep(Duration::from_millis(20));
        };
        if !status.success() {
            return Err(io::Error::other("shell environment failed"));
        }
        let mut bytes = Vec::new();
        file.reopen()?.take(LIMIT + 1).read_to_end(&mut bytes)?;
        if bytes.len() as u64 > LIMIT {
            return Err(io::Error::other("shell environment too large"));
        }
        parse(&bytes).ok_or_else(|| io::Error::other("invalid shell environment"))
    }

    pub(super) fn initialize() {
        if std::env::var_os(MARKER).is_some()
            || std::io::stdin().is_terminal()
            || std::io::stdout().is_terminal()
        {
            return;
        }
        let Some(shell) = std::env::var_os("SHELL") else {
            return;
        };
        let shell = Path::new(&shell);
        if !shell.is_absolute() {
            return;
        }
        let Ok(vars) = collect(shell, TIMEOUT) else {
            return;
        };
        let Ok(exe) = std::env::current_exe() else {
            return;
        };
        let mut command = Command::new(exe);
        command.args(std::env::args_os().skip(1)).env(MARKER, "1");
        for (key, value) in vars {
            if permitted(&key) && (key == "PATH" || std::env::var_os(&key).is_none()) {
                command.env(key, value);
            }
        }
        // On failure keep running with the inherited environment.
        let _ = command.exec();
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        #[test]
        fn parses_nul_records_and_preserves_equals_and_newlines() {
            let vars = parse(b"PATH=/a:/b\0KEY=a=b\nsecond\0").unwrap();
            assert_eq!(
                vars.get(OsStr::new("KEY")),
                Some(&OsString::from("a=b\nsecond"))
            );
            assert!(parse(b"KEY=value").is_none());
            assert!(parse(b"broken\0").is_none());
            assert!(!permitted(OsStr::new("DYLD_INSERT_LIBRARIES")));
            assert!(!permitted(OsStr::new(MARKER)));
            assert!(permitted(OsStr::new("CUSTOM_TOKEN")));
        }
        #[test]
        fn shell_noise_failure_and_timeout_are_handled() -> io::Result<()> {
            use std::os::unix::fs::PermissionsExt;
            let dir = tempfile::tempdir()?;
            let shell = dir.path().join("shell");
            let write = |body: &str| -> io::Result<()> {
                std::fs::write(&shell, body)?;
                std::fs::set_permissions(&shell, std::fs::Permissions::from_mode(0o700))
            };
            write(
                "#!/bin/sh\necho noise\nprintf 'PATH=/custom/bin\\0CUSTOM=hello\\0' > \"$AGENTOR_DESKTOP_SHELL_ENV_FILE\"\n",
            )?;
            let vars = collect(&shell, Duration::from_secs(10))?;
            assert_eq!(
                vars.get(OsStr::new("CUSTOM")),
                Some(&OsString::from("hello"))
            );
            write("#!/bin/sh\nexit 1\n")?;
            assert!(collect(&shell, Duration::from_secs(10)).is_err());
            write("#!/bin/sh\nexec /bin/sleep 5\n")?;
            assert_eq!(
                collect(&shell, Duration::from_millis(50))
                    .unwrap_err()
                    .kind(),
                io::ErrorKind::TimedOut
            );
            Ok(())
        }
        #[test]
        fn collects_real_shell_environment() {
            let vars = collect(Path::new("/bin/sh"), Duration::from_secs(3)).unwrap();
            assert!(vars.contains_key(OsStr::new("PATH")));
        }
    }
}

pub(crate) fn initialize() {
    #[cfg(unix)]
    unix::initialize();
}
