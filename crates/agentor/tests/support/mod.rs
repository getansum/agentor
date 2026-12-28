//! Drive a scripted HTTP exchange until the fixture child exits or the next request arrives.
use std::{
    fs::File,
    io::{self, Read, Seek},
    net::{TcpListener, TcpStream},
    process::{Child, ChildStdin, Command, Output},
    thread,
    time::{Duration, Instant},
};

pub mod binary;

pub const TIMEOUT: Duration = Duration::from_secs(10);

pub trait FixtureCommand {
    fn spawn_fixture(&mut self) -> io::Result<FixtureChild>;
}

pub struct FixtureChild {
    process: Child,
    pub stdin: Option<ChildStdin>,
    stdout: File,
    stderr: File,
}

impl FixtureCommand for Command {
    fn spawn_fixture(&mut self) -> io::Result<FixtureChild> {
        // A full pipe must never block the child while the test is serving HTTP.
        let stdout = tempfile::tempfile()?;
        let stderr = tempfile::tempfile()?;
        let mut process = self
            .stdout(stdout.try_clone()?)
            .stderr(stderr.try_clone()?)
            .spawn()?;
        Ok(FixtureChild {
            stdin: process.stdin.take(),
            process,
            stdout,
            stderr,
        })
    }
}

impl Drop for FixtureChild {
    fn drop(&mut self) {
        // Also reap on assertion failure, malformed requests and timeouts.
        if !matches!(self.process.try_wait(), Ok(Some(_))) {
            let _ = self.process.kill();
            let _ = self.process.wait();
        }
    }
}

impl FixtureChild {
    pub fn output(&mut self) -> io::Result<Output> {
        Ok(Output {
            status: self
                .process
                .try_wait()?
                .ok_or_else(|| io::Error::other("CLI still running"))?,
            stdout: tail(&mut self.stdout, u64::MAX)?,
            stderr: tail(&mut self.stderr, u64::MAX)?,
        })
    }
}

fn tail(file: &mut File, limit: u64) -> io::Result<Vec<u8>> {
    let offset = file.metadata()?.len().saturating_sub(limit);
    file.seek(io::SeekFrom::Start(offset))?;
    let mut data = Vec::new();
    file.take(limit).read_to_end(&mut data)?;
    Ok(data)
}

pub fn accept_request(
    listener: &TcpListener,
    child: &mut FixtureChild,
) -> io::Result<Option<TcpStream>> {
    listener.set_nonblocking(true)?;
    let deadline = Instant::now() + TIMEOUT;
    loop {
        let exited = child.process.try_wait()?.is_some();
        match listener.accept() {
            Ok((stream, _)) => {
                stream.set_nonblocking(false)?;
                stream.set_read_timeout(Some(TIMEOUT))?;
                stream.set_write_timeout(Some(TIMEOUT))?;
                return Ok(Some(stream));
            }
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
            Err(error) => return Err(error),
        }
        if exited {
            return Ok(None);
        }
        if Instant::now() >= deadline {
            // Reap before seeking: the child and test can share file offsets.
            let _ = child.process.kill();
            child.process.wait()?;
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                format!(
                    "CLI neither exited nor requested model output; stdout tail: {:?}; stderr tail: {:?}",
                    tail(&mut child.stdout, 4096)
                        .map(|bytes| String::from_utf8_lossy(&bytes).into_owned()),
                    tail(&mut child.stderr, 4096)
                        .map(|bytes| String::from_utf8_lossy(&bytes).into_owned()),
                ),
            ));
        }
        thread::sleep(Duration::from_millis(10));
    }
}

pub fn wait_without_model_request(
    listener: &TcpListener,
    mut child: FixtureChild,
) -> io::Result<Output> {
    drop(child.stdin.take());
    if accept_request(listener, &mut child)?.is_some() {
        return Err(io::Error::other("unexpected request to the model fixture"));
    }
    child.output()
}
