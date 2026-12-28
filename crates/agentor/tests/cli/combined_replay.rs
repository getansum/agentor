//! Offline P2.3 regression: only the loopback SSE provider is scripted.
use super::{
    fixture_tool_call, respond_to_fixture, session_fixture_command_in, session_model_fixture,
    support::binary::environment,
};
use agentor_core::{GoalSnapshot, GoalStatus};
use agentor_model::Message;
use agentor_process::{CancellationToken, ExecTermination, Terminal};
use agentor_runtime::{
    InputKind, PendingInput, PendingMessage, SessionId,
    application::{EnvironmentRoot, session_tape},
    saved_sessions::SavedSessions,
};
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
async fn ready_after(terminal: &Terminal, reply: &str) {
    wait_for(|| {
        let output = terminal.output().ok()?;
        let output = String::from_utf8_lossy(&output.bytes);
        let (_, after_reply) = output.rsplit_once(reply)?;
        after_reply.contains("Ready").then_some(())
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

fn result_content<'a>(request: &'a Value, id: &str) -> &'a str {
    let Some(content) = messages(request)
        .iter()
        .find(|m| m["tool_call_id"] == id)
        .and_then(|m| m["content"].as_str())
    else {
        panic!("missing result for {id}: {:?}", messages(request));
    };
    super::without_status(content)
}

fn result(request: &Value, id: &str) -> Value {
    let content = result_content(request, id);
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
/// The coordinator's session of the project.
fn session(root: &Path) -> Result<(SavedSessions, SessionId)> {
    let sessions = SavedSessions::new(root, EnvironmentRoot::at(environment()))?;
    let id = sessions
        .list()?
        .into_iter()
        .next()
        .ok_or("no saved session")?;
    Ok((sessions, id))
}

/// Its dialogue, goal and input queue as saved now.
struct Saved {
    history: Vec<Message>,
    goal: Option<GoalSnapshot>,
    queue: Vec<PendingMessage>,
    unconfirmed: Vec<PendingMessage>,
}

fn saved(root: &Path) -> Result<Saved> {
    let (_, id) = session(root)?;
    let tape = session_tape(EnvironmentRoot::at(environment()), &id, root)?;
    let queue = PendingInput::default();
    queue.restore(tape.clone())?;
    Ok(Saved {
        history: tape.restore()?.history.messages,
        goal: tape.goal()?,
        queue: queue.snapshot().1,
        unconfirmed: queue.unconfirmed(),
    })
}

async fn console<T>(
    root: &Path,
    phase: &str,
    drive: impl AsyncFnOnce(&Terminal) -> Result<T>,
) -> Result<T> {
    let terminal = super::support::binary::terminal(
        root,
        &[
            "--config".into(),
            "config.toml".into(),
            "--trust-db".into(),
            "trust.sqlite3".into(),
            "--mode".into(),
            "bypass".into(),
        ],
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
            "{phase}: {error}; CLI tail: {}",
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
    let status = session_fixture_command_in(root, environment())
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
    Ok((listener, json!({"script":script})))
}

async fn seed(terminal: &Terminal, listener: &TcpListener, counts: &mut Counts) -> Result<()> {
    visible(terminal, "Ready").await;
    enter(terminal, SEED).await?;
    Request::next(listener)
        .await?
        .text(counts, "Baseline observed.")
        .await?;
    // A visible reply can still be streaming. The next prompt belongs to a
    // separate turn, not to the foreground turn's steering queue.
    ready_after(terminal, "Baseline observed.").await;
    // The compactor intentionally retains its two most recent covered turns.
    // Include two short observations so the oldest seed is actually reduced.
    for (prompt, reply) in [
        ("Record fixture scope.", "Scope recorded."),
        ("Record fixture inputs.", "Inputs recorded."),
    ] {
        enter(terminal, prompt).await?;
        Request::next(listener).await?.text(counts, reply).await?;
        ready_after(terminal, reply).await;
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
    let reads = console(root, "pause on unchanged reads", async |terminal| {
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
    let goal = saved(root)?.goal.ok_or("no saved goal")?;
    assert_eq!(goal.status, GoalStatus::Active);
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
    console(
        root,
        "steer the live turn and save its question",
        async |terminal| {
            seed(terminal, &listener, &mut coordinator).await?;
            for i in 0..reads {
                let request = Request::next(&listener).await?;
                if i + 1 == reads {
                    // Hold the exact SSE response which triggered pause without input.
                    // Wait for durable guidance rather than guessing timing.
                    enter(terminal, STEER).await?;
                    wait_for(|| {
                        saved(root).ok().filter(|saved| {
                            saved.queue.first().is_some_and(|message| {
                                message.kind == InputKind::Steer && message.text == STEER
                            })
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
                saved(root).ok().filter(|saved| {
                    saved
                        .queue
                        .first()
                        .is_some_and(|message| message.text == NEXT)
                })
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
            assert!(
                result_content(&req, "spec")
                    .lines()
                    .any(|line| line.ends_with(&format!(" | {MARKER}")))
            );
            visible(terminal, "Answer ›").await;
            terminal.write("\u{1b}").await?;
            visible(terminal, "Question pending").await;
            enter(terminal, "/exit").await?;
            Ok(())
        },
    )
    .await?;
    assert_eq!(saved(root)?.queue[0].text, NEXT);
    let (sessions, id) = session(root)?;
    assert_eq!(
        sessions.question(&id)?.ok_or("no saved question")?.text,
        QUESTION
    );

    console(root, "answer, verify and compact", async |terminal| {
        visible(terminal, "Answer ›").await;
        assert!(matches!(listener.accept(), Err(error) if error.kind() == io::ErrorKind::WouldBlock));
        enter(terminal, MARKER).await?;
        let req = Request::next(&listener).await?.tool(&mut coordinator, "read", "body", json!({"path":"body.txt"})).await?;
        assert!(req["messages"].as_array().is_some_and(|messages| messages.iter().any(|m| m["tool_call_id"] == "ask" && m["content"].as_str().is_some_and(|s| s.contains(MARKER)))));
        assert_eq!(content_count(&req, NEXT), 0);
        let req = Request::next(&listener).await?.reply(|request| {
            let _body = result_content(request, "body");
            fixture_tool_call("edit", "edit", json!({"path":"body.txt",
                "changes":[{"old":"old marker","new":MARKER}]}))
        }, &mut coordinator).await?;
        assert_eq!(content_count(&req, STEER), 1);
        let req = Request::next(&listener).await?.tool(&mut coordinator, "shell", "check", check.clone()).await?;
        assert_eq!(result(&req, "edit")["status"], "edited");
        Request::next(&listener).await?.reply(|request| {
            let checked = result_content(request, "check");
            assert!(checked.lines().any(|line| line.starts_with("exit 0 (")), "{checked}");
            fixture_tool_call("session_goal", "checks", json!({"action":"checks"}))
        }, &mut coordinator).await?;
        let goal = serde_json::to_value(saved(root)?.goal)?;
        let goal_for_verify = goal.clone();
        Request::next(&listener).await?.reply(move |request| {
            let checked = result(request, "checks");
            let Some(check_id) = checked["checks"][0]["id"].as_i64() else {
                panic!("missing saved check id: {checked}");
            };
            fixture_tool_call("session_goal", "verify", json!({"action":"verify","id":goal_for_verify["id"],"revision":goal_for_verify["revision"],"passed":true,"check_ids":[check_id],"coverage":["Fixture matches spec.txt"],"evidence":"body.txt and spec.txt match."}))
        }, &mut coordinator).await?;
        let req = Request::next(&listener).await?.tool(&mut coordinator, "session_goal", "complete", json!({"action":"complete","id":goal["id"],"revision":goal["revision"]})).await?;
        assert_eq!(result(&req, "verify")["goal"]["verification"]["passed"], true);
        let req = Request::next(&listener).await?.text(&mut coordinator, DONE).await?;
        // The tool only nominates completion; the final Stop must commit it.
        assert_eq!(result(&req, "complete")["goal"]["id"], goal["id"]);
        // Streamed text is visible before the live receipt has finished. Wait
        // for the editor to become ready again, not for the startup Ready.
        ready_after(terminal, DONE).await;
        visible(terminal, "Paused").await;
        enter(terminal, "/compact-generate 3").await?;
        let req = Request::next(&listener).await?.text(&mut compaction, SUMMARY).await?;
        assert_eq!(content_count(&req, SEED), 1);
        visible(terminal, "Summary applied").await;
        enter(terminal, "/exit").await?;
        Ok(())
    }).await?;

    console(root, "resume the saved queue", async |terminal| {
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
        ready_after(terminal, "Acceptance retained.").await;
        enter(terminal, "/exit").await?;
        Ok(())
    })
    .await?;

    let after = saved(root)?;
    let goal = after.goal.ok_or("no saved goal")?;
    assert_eq!(goal.status, GoalStatus::Completed);
    assert!(after.queue.is_empty() && after.unconfirmed.is_empty());
    let history = serde_json::to_string(&after.history)?;
    for marker in [SEED, STEER, NEXT, DONE] {
        assert_eq!(history.matches(marker).count(), 1, "history: {marker}");
    }
    assert_eq!(
        fs::read_to_string(root.join("body.txt"))?,
        format!("{MARKER}\n")
    );
    println!(
        "{}",
        json!({"scenario":"steering-at-pause", "coordinator": coordinator.report(), "compaction": compaction.report(), "worker_attempts": [],
        "repeated_reads":reads-1,"approach_changes":["switch to spec.txt after steering"],
        "context_reductions":["three turns summarized, oldest seed omitted from request and retained on the tape"], "result":"verified complete"})
    );
    Ok(())
}
