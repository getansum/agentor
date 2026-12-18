#![cfg(any(target_os = "linux", target_os = "macos"))]

use std::{
    error::Error,
    fs::{self, File},
    io::{self, BufRead, BufReader, Read, Write},
    net::{TcpListener, TcpStream},
    os::raw::c_int,
    process::{Child, Command, Stdio},
    thread,
    time::{Duration, Instant},
};

use agentor_storage::{SessionId, SessionStore};
use serde_json::{Value, json};

const TIMEOUT: Duration = Duration::from_secs(10);
const POLL_INTERVAL: Duration = Duration::from_millis(10);
const PROMPT: &str = "Interrupt this response";
const SESSION: &str = "cancel-test";
const PARTIAL: &str = "Partial response";
const SIGINT: c_int = 2;

unsafe extern "C" {
    fn kill(pid: c_int, signal: c_int) -> c_int;
}

#[test]
fn ctrl_c_cancels_headless_json() -> Result<(), Box<dyn Error>> {
    check_interruption("json", false)
}

#[test]
fn ctrl_c_cancels_headless_jsonl_after_a_text_delta() -> Result<(), Box<dyn Error>> {
    check_interruption("jsonl", false)
}

#[test]
fn abrupt_exit_preserves_admitted_prompt_without_committing_partial_reply()
-> Result<(), Box<dyn Error>> {
    check_interruption("jsonl", true)
}

fn check_interruption(format: &str, abrupt: bool) -> Result<(), Box<dyn Error>> {
    let directory = tempfile::tempdir()?;
    let listener = TcpListener::bind("127.0.0.1:0")?;
    listener.set_nonblocking(true)?;
    let address = listener.local_addr()?;
    fs::write(
        directory.path().join("config.toml"),
        format!(
            "[defaults]\nmodel = 'fixture/default'\n\
             [providers.fixture]\ntype = 'openai-compatible'\ndiscovery=false\nbase_url = 'http://{address}/v1'\n\
             api_key_env = 'AGENTOR_HEADLESS_CANCEL_FIXTURE_KEY'\n\
             [providers.fixture.models.default]\nid = 'fixture'\n"
        ),
    )?;
    let stdout = directory.path().join("stdout");
    let stderr = directory.path().join("stderr");
    let mut child = TestChild(
        Command::new(env!("CARGO_BIN_EXE_agentor"))
            .current_dir(directory.path())
            .env("NO_PROXY", "127.0.0.1")
            .env_remove("AGENTOR_HEADLESS_CANCEL_FIXTURE_KEY")
            .args(["run", "--config", "config.toml", "--format", format])
            .args(["--session-db", "sessions.sqlite3", "--session", SESSION])
            .arg(PROMPT)
            .stdin(Stdio::null())
            .stdout(File::create(&stdout)?)
            .stderr(File::create(&stderr)?)
            .spawn()?,
    );

    // The CLI polls its SIGINT listener before starting the model operation.
    let deadline = Instant::now() + TIMEOUT;
    let mut stream = loop {
        match listener.accept() {
            Ok((stream, _)) => break stream,
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                child.wait_for_fixture(deadline, "model request")?;
            }
            Err(error) => return Err(error.into()),
        }
    };
    let request = read_request(&mut stream)?;
    assert_eq!(
        request["messages"][1],
        json!({"role": "user", "content": PROMPT})
    );
    let chunk = json!({"choices": [{"index": 0, "delta": {"content": PARTIAL}}]});
    // Close-delimited SSE: leave the socket open and never send a terminal event.
    write!(
        stream,
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\ndata: {chunk}\n\n"
    )?;
    let delta = json!({"type": "text_delta", "text": PARTIAL});
    if format == "jsonl" {
        let deadline = Instant::now() + TIMEOUT;
        loop {
            let output = fs::read(&stdout)?;
            if let Some(newline) = output.iter().position(|&byte| byte == b'\n') {
                assert_eq!(serde_json::from_slice::<Value>(&output[..newline])?, delta);
                break;
            }
            child.wait_for_fixture(deadline, "JSONL text delta")?;
        }
    }
    if abrupt {
        child.0.kill()?;
    } else {
        child.interrupt()?;
    }
    let deadline = Instant::now() + TIMEOUT;
    let status = loop {
        if let Some(status) = child.0.try_wait()? {
            break status;
        }
        pause(deadline, "CLI exit after SIGINT")?;
    };
    drop(stream);

    let output = fs::read_to_string(&stdout)?;
    if abrupt {
        use std::os::unix::process::ExitStatusExt;
        assert!(status.signal().is_some());
        let records = output
            .lines()
            .map(serde_json::from_str)
            .collect::<Result<Vec<Value>, _>>()?;
        assert_eq!(records, [delta]);
    } else {
        assert_eq!(
            status.code(),
            Some(1),
            "stdout: {output}\nstderr: {}",
            fs::read_to_string(stderr)?
        );
        let result = json!({"type": "result", "session_id": SESSION, "artifacts": [],
        "status": "failed", "error": "cancelled"});
        if format == "jsonl" {
            let records = output
                .lines()
                .map(serde_json::from_str)
                .collect::<Result<Vec<Value>, _>>()?;
            assert_eq!(records, [delta, result]);
        } else {
            assert_eq!(serde_json::from_str::<Value>(&output)?, result);
        }
    }
    let saved = SessionStore::load_existing(
        directory.path().join("sessions.sqlite3"),
        &SessionId::new(SESSION)?,
    )?
    .ok_or("missing snapshot for the admitted prompt")?;
    let snapshot: Value = serde_json::from_slice(&saved.bytes)?;
    assert_eq!(
        snapshot["messages"],
        json!([{"role": "user", "content": PROMPT}])
    );
    assert!(snapshot["question"].is_null());
    Ok(())
}

fn read_request(stream: &mut TcpStream) -> io::Result<Value> {
    stream.set_nonblocking(false)?;
    stream.set_read_timeout(Some(TIMEOUT))?;
    stream.set_write_timeout(Some(TIMEOUT))?;
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    reader.read_line(&mut line)?;
    assert_eq!(line, "POST /v1/chat/completions HTTP/1.1\r\n");
    let mut length = None;
    loop {
        line.clear();
        if reader.read_line(&mut line)? == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "HTTP request headers",
            ));
        }
        if line == "\r\n" {
            break;
        }
        if let Some((name, value)) = line.split_once(':')
            && name.eq_ignore_ascii_case("content-length")
        {
            length = Some(value.trim().parse().map_err(io::Error::other)?);
        }
    }
    let mut body = vec![0; length.ok_or_else(|| io::Error::other("missing HTTP content-length"))?];
    reader.read_exact(&mut body)?;
    Ok(serde_json::from_slice(&body)?)
}

struct TestChild(Child);

impl TestChild {
    fn wait_for_fixture(&mut self, deadline: Instant, activity: &str) -> io::Result<()> {
        if let Some(status) = self.0.try_wait()? {
            return Err(io::Error::other(format!(
                "CLI exited with {status} before {activity}"
            )));
        }
        pause(deadline, activity)
    }

    fn interrupt(&mut self) -> io::Result<()> {
        let pid = c_int::try_from(self.0.id()).map_err(io::Error::other)?;
        if pid <= 1 || self.0.try_wait()?.is_some() {
            return Err(io::Error::other("CLI has no live child PID to interrupt"));
        }
        // SAFETY: Linux and macOS use c_int for pid_t and 2 for SIGINT. A
        // positive PID targets only this unreaped child, whose PID cannot be reused.
        if unsafe { kill(pid, SIGINT) } == -1 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
}

impl Drop for TestChild {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn pause(deadline: Instant, activity: &str) -> io::Result<()> {
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        return Err(io::Error::new(
            io::ErrorKind::TimedOut,
            format!("timed out waiting for {activity}"),
        ));
    }
    thread::sleep(POLL_INTERVAL.min(remaining));
    Ok(())
}
