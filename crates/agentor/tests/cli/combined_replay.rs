//! Offline P2.3 regression: only the loopback SSE provider is scripted.
use super::{
    fixture_tool_call, respond_to_fixture, session_fixture_command, session_model_fixture,
};
use agentor_process::{CancellationToken, ExecTermination, Terminal};
use agentor_runtime::saved_sessions::SavedSessions;
use agentor_storage::SessionStore;
use serde_json::{Value, json};
use std::{error::Error, fs, io, net::TcpListener, path::Path, time::Duration};

type Result<T> = std::result::Result<T, Box<dyn Error>>;
const SEED: &str = "Record the initial fixture state.";
const TASK: &str = "Repair the fixture and verify it.";
const STEER: &str = "Read spec.txt instead of rereading body.txt.";
const NEXT: &str = "Report the final verification again.";
const QUESTION: &str = "Which marker should be written?";
const MARKER: &str = "approved-marker";
const SUMMARY: &str = "The fixture was initially recorded before repair.";
const DONE: &str = "Verified replay fixture.";

#[derive(Default)]
struct Counts {
    requests: usize,
    message_bytes: usize,
}
impl Counts {
    fn add(&mut self, request: &Value) {
        self.requests += 1;
        self.message_bytes += request["messages"].to_string().len();
    }
    fn report(&self) -> Value {
        json!({"requests": self.requests, "message_json_bytes": self.message_bytes,
            "input_tokens": null, "cached_input_tokens": null, "output_tokens": null, "cost": null})
    }
}

async fn wait_for<T>(mut observe: impl FnMut() -> Option<T>) -> T {
    loop {
        if let Some(value) = observe() {
            return value;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}
async fn visible(terminal: &Terminal, marker: &str) {
    wait_for(|| {
        String::from_utf8_lossy(&terminal.output().ok()?.bytes)
            .contains(marker)
            .then_some(())
    })
    .await;
}
async fn enter(terminal: &Terminal, text: &str) -> Result<()> {
    terminal.write(text).await?;
    // Submit after the platform PTY has had time to consume the text.
    tokio::time::sleep(Duration::from_millis(100)).await;
    terminal.write("\r").await?;
    Ok(())
}

struct Request(std::net::TcpStream);
impl Request {
    async fn next(listener: &TcpListener) -> Result<Self> {
        wait_for(|| match listener.accept() {
            Ok((stream, _)) => Some(Ok(Self(stream))),
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => None,
            Err(error) => Some(Err(error.into())),
        })
        .await
    }
    async fn reply(
        self,
        response: impl FnOnce(&Value) -> String + Send + 'static,
        counts: &mut Counts,
    ) -> Result<Value> {
        let (_, request) =
            tokio::task::spawn_blocking(move || respond_to_fixture(self.0, |r| Ok(response(r))))
                .await??;
        counts.add(&request);
        Ok(request)
    }
    async fn tool(self, counts: &mut Counts, name: &str, id: &str, args: Value) -> Result<Value> {
        let response = fixture_tool_call(name, id, args);
        let request = self.reply(move |_| response, counts).await?;
        assert!(
            request["tools"]
                .as_array()
                .is_some_and(|tools| tools.iter().any(|tool| tool["function"]["name"] == name)),
            "missing tool {name}"
        );
        Ok(request)
    }
    async fn text(self, counts: &mut Counts, text: &str) -> Result<Value> {
        let chunk =
            json!({"choices":[{"index":0,"delta":{"content":text},"finish_reason":"stop"}]});
        self.reply(
            move |_| format!("data: {chunk}\n\ndata: [DONE]\n\n"),
            counts,
        )
        .await
    }
}

fn messages(request: &Value) -> &[Value] {
    let Some(messages) = request["messages"].as_array() else {
        panic!("missing provider messages");
    };
    messages
}

fn result(request: &Value, id: &str) -> Value {
    let Some(content) = messages(request)
        .iter()
        .find(|m| m["tool_call_id"] == id)
        .and_then(|m| m["content"].as_str())
    else {
        panic!("missing result for {id}: {:?}", messages(request));
    };
    let value: Value = serde_json::from_str(content)
        .unwrap_or_else(|error| panic!("invalid JSON tool result for {id}: {error}"));
    assert!(value.get("error").is_none(), "{id}: {value}");
    value
}
fn content_count(request: &Value, marker: &str) -> usize {
    messages(request)
        .iter()
        .filter(|m| m["content"].as_str().is_some_and(|s| s.contains(marker)))
        .count()
}
fn saved(root: &Path) -> Result<(Value, Value)> {
    let database = root.join(".agentor/local/sessions.sqlite3");
    let id = SavedSessions::new(root, database.clone())?
        .list()?
        .into_iter()
        .next()
        .ok_or("no saved session")?;
    let store = SessionStore::open(&database)?;
    let state = serde_json::from_slice(&store.load(&id)?.ok_or("no session payload")?.bytes)?;
    let queue = store
        .pending_input(&id)?
        .map(|bytes| serde_json::from_slice(&bytes))
        .transpose()?
        .unwrap_or(Value::Null);
    Ok((state, queue))
}

async fn console<T>(root: &Path, drive: impl AsyncFnOnce(&Terminal) -> Result<T>) -> Result<T> {
    let terminal = Terminal::spawn(
        Path::new(env!("CARGO_BIN_EXE_agentor")),
        &[
            "--config".into(),
            "config.toml".into(),
            "--trust-db".into(),
            "trust.sqlite3".into(),
            "--mode".into(),
            "bypass".into(),
        ],
        root,
    )
    .await?;
    let cancel = CancellationToken::new();
    let driver = async {
        let outcome = tokio::time::timeout(Duration::from_secs(35), drive(&terminal)).await;
        if !matches!(outcome, Ok(Ok(_))) {
            cancel.cancel();
        }
        outcome?
    };
    let (status, output) = tokio::join!(
        tokio::time::timeout(Duration::from_secs(40), terminal.run(cancel.clone())),
        driver
    );
    let output = output.map_err(|error| {
        let output = terminal.output().map_or_else(|_| vec![], |o| o.bytes);
        let tail = &output[output.len().saturating_sub(4096)..];
        io::Error::other(format!(
            "{error}; CLI tail: {}",
            String::from_utf8_lossy(tail)
        ))
    })?;
    assert_eq!(status??, (ExecTermination::Exited, Some(0)));
    Ok(output)
}

fn setup(root: &Path) -> Result<(TcpListener, Value)> {
    let listener = session_model_fixture(root)?;
    let config = root.join("config.toml");
    fs::write(
        &config,
        fs::read_to_string(&config)?.replace(
            "api_key_env = \"AGENTOR_HEADLESS_FIXTURE_KEY\"",
            "api_key = 'offline-fixture'",
        ) + "context_window = 64000\n",
    )?;
    fs::write(root.join("body.txt"), "old marker\n")?;
    fs::write(root.join("spec.txt"), format!("{MARKER}\n"))?;
    let script = if cfg!(windows) {
        "if ((Get-Content -Raw body.txt).Trim() -cne (Get-Content -Raw spec.txt).Trim()) { exit 1 }"
    } else {
        "cmp body.txt spec.txt"
    };
    let check = approve_check(root, script, &["body.txt", "spec.txt"])?;
    Ok((listener, check))
}

pub(super) fn approve_check(root: &Path, script: &str, inputs: &[&str]) -> Result<Value> {
    let status = session_fixture_command(root)
        .args([
            "workspace",
            "trust-set",
            "--trust-db",
            "trust.sqlite3",
            "--confirm",
            "trusted",
        ])
        .output()?;
    assert!(status.status.success(), "{status:?}");
    let contract = root.join(".agentor/checks.json");
    fs::create_dir_all(root.join(".agentor"))?;
    let document = json!({"body":{"script":script,"criteria":[0],"inputs":inputs}}).to_string();
    fs::write(&contract, &document)?;
    let output = session_fixture_command(root)
        .args(["checks", "inspect"])
        .output()?;
    assert!(output.status.success(), "{output:?}");
    let inspected: Value = serde_json::from_slice(&output.stdout)?;
    let digest = inspected["digest"]
        .as_str()
        .ok_or("missing contract digest")?;
    let output = session_fixture_command(root)
        .args(["checks", "approve", "--confirm", digest])
        .output()?;
    assert!(output.status.success(), "{output:?}");
    Ok(json!({"script":script,"check":"body"}))
}

async fn seed(terminal: &Terminal, listener: &TcpListener, counts: &mut Counts) -> Result<()> {
    visible(terminal, "Ready").await;
    enter(terminal, SEED).await?;
    Request::next(listener)
        .await?
        .text(counts, "Baseline observed.")
        .await?;
    visible(terminal, "Baseline observed.").await;
    // The compactor intentionally retains its two most recent covered turns.
    // Include two short observations so the oldest seed is actually reduced.
    for (prompt, reply) in [
        ("Record fixture scope.", "Scope recorded."),
        ("Record fixture inputs.", "Inputs recorded."),
    ] {
        enter(terminal, prompt).await?;
        Request::next(listener).await?.text(counts, reply).await?;
        visible(terminal, reply).await;
    }
    enter(terminal, TASK).await?;
    Request::next(listener)
        .await?
        .tool(
            counts,
            "session_goal",
            "goal",
            json!({"action":"start","outcome":TASK}),
        )
        .await?;
    Ok(())
}
async fn repeated(request: Request, counts: &mut Counts, index: usize) -> Result<Value> {
    request
        .tool(
            counts,
            "read",
            &format!("repeat-{index}"),
            json!({"path":"body.txt","start_line":1,"end_line":1}),
        )
        .await
}
async fn negative(root: &Path, listener: &TcpListener) -> Result<usize> {
    let mut counts = Counts::default();
    let reads = console(root, async |terminal| {
        seed(terminal, listener, &mut counts).await?;
        let mut reads = 0;
        let mut replanned = false;
        loop {
            tokio::select! {
                request = Request::next(listener) => {
                    let request = repeated(request?, &mut counts, reads).await?;
                    if reads == 0 { result(&request, "goal"); }
                    replanned |= content_count(&request, "same unchanged lines") > 0;
                    reads += 1;
                }
                () = visible(terminal, "source inspection yielded no new findings") => break,
            }
        }
        assert!(replanned, "no replan before pause");
        enter(terminal, "/exit").await?;
        Ok(reads)
    })
    .await?;
    let (state, _) = saved(root)?;
    assert_eq!(state["goal"]["status"], "active");
    assert_eq!(fs::read_to_string(root.join("body.txt"))?, "old marker\n");
    println!(
        "{}",
        json!({"scenario":"unchanged-loop", "coordinator":counts.report(),"repeated_reads":reads-1,"result":"paused with active goal"})
    );
    Ok(reads)
}

#[tokio::test]
async fn portable_combined_cli_replay() -> Result<()> {
    // The PTY driver inherits its environment. Isolate the local account's
    // approval store without changing any process-global environment in tests.
    const CHILD: &str = "AGENTOR_COMBINED_REPLAY_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let home = tempfile::tempdir()?;
        let status = std::process::Command::new(std::env::current_exe()?)
            .args([
                "--exact",
                "combined_replay::portable_combined_cli_replay",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .env("HOME", home.path())
            .env("USERPROFILE", home.path())
            .env("NO_PROXY", "127.0.0.1")
            .env_remove("AGENTOR_LOG_DIR")
            .status()?;
        assert!(status.success(), "isolated replay subprocess: {status}");
        return Ok(());
    }
    let baseline = tempfile::tempdir()?;
    let (listener, _) = setup(baseline.path())?;
    let reads = negative(baseline.path(), &listener).await?;
    let directory = tempfile::tempdir()?;
    let root = directory.path();
    let (listener, check) = setup(root)?;
    let mut coordinator = Counts::default();
    let mut compaction = Counts::default();
    console(root, async |terminal| {
        seed(terminal, &listener, &mut coordinator).await?;
        for i in 0..reads {
            let request = Request::next(&listener).await?;
            if i + 1 == reads {
                // Hold the exact SSE response which triggered pause without input.
                // Wait for durable guidance rather than guessing timing.
                enter(terminal, STEER).await?;
                wait_for(|| {
                    saved(root).ok().filter(|(_, q)| {
                        q["messages"][0]["kind"] == "Steer" && q["messages"][0]["text"] == STEER
                    })
                })
                .await;
            }
            repeated(request, &mut coordinator, i).await?;
        }
        let steered = Request::next(&listener).await?;
        enter(terminal, "/queue pause").await?;
        visible(terminal, "Paused").await;
        enter(terminal, &format!("/next {NEXT}")).await?;
        wait_for(|| {
            saved(root)
                .ok()
                .filter(|(_, q)| q["messages"][0]["text"] == NEXT)
        })
        .await;
        let steered = steered
            .tool(&mut coordinator, "read", "spec", json!({"path":"spec.txt"}))
            .await?;
        assert_eq!(content_count(&steered, STEER), 1);
        assert_eq!(content_count(&steered, NEXT), 0);
        let req = Request::next(&listener)
            .await?
            .tool(
                &mut coordinator,
                "question",
                "ask",
                json!({"question":QUESTION}),
            )
            .await?;
        assert_eq!(result(&req, "spec")["lines"][0]["text"], MARKER);
        visible(terminal, "Answer ›").await;
        terminal.write("\u{1b}").await?;
        visible(terminal, "Question pending").await;
        enter(terminal, "/exit").await?;
        Ok(())
    })
    .await?;
    let (_, queue) = saved(root)?;
    assert_eq!(queue["messages"][0]["text"], NEXT);
    let journal = SavedSessions::new(root, root.join(".agentor/local/sessions.sqlite3"))?;
    let id = journal
        .list()?
        .into_iter()
        .next()
        .ok_or("no saved session")?;
    assert_eq!(
        journal.question(&id)?.ok_or("no saved question")?.text,
        QUESTION
    );

    console(root, async |terminal| {
        visible(terminal, "Answer ›").await;
        assert!(matches!(listener.accept(), Err(error) if error.kind() == io::ErrorKind::WouldBlock));
        enter(terminal, MARKER).await?;
        let req = Request::next(&listener).await?.tool(&mut coordinator, "read", "body", json!({"path":"body.txt","for_edit":true})).await?;
        assert!(req["messages"].as_array().is_some_and(|messages| messages.iter().any(|m| m["tool_call_id"] == "ask" && m["content"].as_str().is_some_and(|s| s.contains(MARKER)))));
        assert_eq!(content_count(&req, NEXT), 0);
        let req = Request::next(&listener).await?.reply(|request| {
            let body = result(request, "body");
            fixture_tool_call("edit", "edit", json!({"path":"body.txt","snapshot_id":body["snapshot_id"],
                "changes":[{"old":"old marker","new":MARKER}]}))
        }, &mut coordinator).await?;
        assert_eq!(content_count(&req, STEER), 1);
        let req = Request::next(&listener).await?.tool(&mut coordinator, "shell", "check", check.clone()).await?;
        assert_eq!(result(&req, "edit")["status"], "edited");
        Request::next(&listener).await?.reply(|request| {
            let checked = result(request, "check");
            assert_eq!(checked["exit_code"], 0);
            fixture_tool_call("session_goal", "checks", json!({"action":"checks","check_name":"body","check_criterion":0}))
        }, &mut coordinator).await?;
        let goal = saved(root)?.0["goal"].clone();
        let goal_for_verify = goal.clone();
        Request::next(&listener).await?.reply(move |request| {
            let checked = result(request, "checks");
            let Some(check_id) = checked["checks"][0]["id"].as_i64() else {
                panic!("missing named check id: {checked}");
            };
            fixture_tool_call("session_goal", "verify", json!({"action":"verify","id":goal_for_verify["id"],"revision":goal_for_verify["revision"],"passed":true,"check_ids":[check_id],"coverage":["Fixture matches spec.txt"],"evidence":"body.txt and spec.txt match."}))
        }, &mut coordinator).await?;
        let req = Request::next(&listener).await?.tool(&mut coordinator, "session_goal", "complete", json!({"action":"complete","id":goal["id"],"revision":goal["revision"]})).await?;
        assert_eq!(result(&req, "verify")["goal"]["verification"]["passed"], true);
        let req = Request::next(&listener).await?.text(&mut coordinator, DONE).await?;
        // The tool only nominates completion; the final Stop must commit it.
        assert_eq!(result(&req, "complete")["goal"]["id"], goal["id"]);
        visible(terminal, DONE).await;
        visible(terminal, "Paused").await;
        enter(terminal, "/compact-generate 3").await?;
        let req = Request::next(&listener).await?.text(&mut compaction, SUMMARY).await?;
        assert_eq!(content_count(&req, SEED), 1);
        visible(terminal, "Summary applied").await;
        enter(terminal, "/exit").await?;
        Ok(())
    }).await?;

    console(root, async |terminal| {
        visible(terminal, "Ready").await;
        visible(terminal, "Paused").await;
        assert!(
            matches!(listener.accept(), Err(error) if error.kind() == io::ErrorKind::WouldBlock)
        );
        enter(terminal, "/queue resume").await?;
        let req = Request::next(&listener)
            .await?
            .text(&mut coordinator, "Acceptance retained.")
            .await?;
        assert_eq!(content_count(&req, NEXT), 1);
        assert_eq!(content_count(&req, SUMMARY), 1);
        assert_eq!(content_count(&req, SEED), 0);
        visible(terminal, "Acceptance retained.").await;
        enter(terminal, "/exit").await?;
        Ok(())
    })
    .await?;

    let (after, queue) = saved(root)?;
    assert_eq!(after["goal"]["status"], "completed");
    assert!(queue["messages"].as_array().is_some_and(Vec::is_empty));
    assert!(queue.get("handoffs").is_none());
    for marker in [SEED, STEER, NEXT, DONE] {
        assert_eq!(
            after.to_string().matches(marker).count(),
            1,
            "history: {marker}"
        );
    }
    assert_eq!(
        fs::read_to_string(root.join("body.txt"))?,
        format!("{MARKER}\n")
    );
    println!(
        "{}",
        json!({"scenario":"steering-at-pause", "coordinator": coordinator.report(), "compaction": compaction.report(), "worker_attempts": [],
        "repeated_reads":reads-1,"approach_changes":["switch to spec.txt after steering"],
        "context_reductions":["three turns summarized, oldest seed omitted from request and retained in SQLite"], "result":"verified complete"})
    );
    Ok(())
}
