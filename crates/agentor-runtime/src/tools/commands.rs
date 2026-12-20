use std::{
    collections::BTreeMap,
    error::Error,
    ffi::OsString,
    io,
    path::{Path, PathBuf},
    sync::{Arc, OnceLock},
};

use agentor_core::{PermissionDecision, PermissionPolicy};
use agentor_model::{CancellationToken, ToolCall};
use agentor_process::Terminal;
use agentor_protocol::CommandExecution;
use agentor_tasks::{TaskId, TaskInfo, TaskKind, TaskOutcome, TaskOwner, TaskRegistry};
use agentor_tools::builtin::commands::{Command, Process, default_shell_name};
use serde_json::{Value, json};

use crate::{
    journal::{ExternalActionAttempt, ExternalActionStatus, ExternalActions},
    permissions::PermissionRequests,
    process::{
        DiagnosticPage, ExecOutcome, ExecTermination, LiveCapture, LiveOutputs, LocalCommand,
        run_authorized_retained,
    },
    tasks::{ProcessRegistry, ProcessTask},
};

pub(super) fn available(policy: PermissionPolicy) -> bool {
    !matches!(
        LocalCommand::permission(policy),
        PermissionDecision::Deny(_)
    )
}

const BACKGROUND_HINT: &str = "Background completions appear in turn context. Continue independent work; do not poll. When blocked, use process_wait with id and optionally also:[other pending ids]. On review_progress, inspect process_output and decide whether to wait, diagnose or stop.";

pub(super) struct Processes {
    pub(super) supervisor: crate::supervisor::Supervisor,
    output: BTreeMap<usize, crate::process::watchdog::Output>,
    pub(super) tasks: ProcessRegistry,
    pub(super) registered: Option<Box<dyn Fn(ProcessTask, String) + Send + Sync>>,
    terminals: BTreeMap<usize, Arc<Terminal>>,
    live_outputs: LiveOutputs,
    live_attempts: BTreeMap<usize, Arc<OnceLock<i64>>>,
    external_actions: Option<ExternalActions>,
}

impl Default for Processes {
    fn default() -> Self {
        Self {
            registered: None,
            supervisor: Default::default(),
            output: BTreeMap::new(),
            tasks: Arc::new(TaskRegistry::new([(
                TaskKind::Process,
                const { std::num::NonZeroU16::new(4).unwrap() },
            )])),
            terminals: BTreeMap::new(),
            live_outputs: LiveOutputs::default(),
            live_attempts: BTreeMap::new(),
            external_actions: None,
        }
    }
}

impl Processes {
    pub(super) fn set_external_actions(&mut self, scope: Option<ExternalActions>) {
        if !self
            .external_actions
            .as_ref()
            .zip(scope.as_ref())
            .is_some_and(|(old, new)| old.same_diagnostic_owner(new))
        {
            self.live_outputs = LiveOutputs::default();
            self.live_attempts.clear();
        }
        self.external_actions = scope;
    }

    #[allow(
        dead_code,
        reason = "the dispatcher uses the owned reader to move I/O off the async runtime"
    )]
    pub(super) fn diagnostic_page(
        &self,
        attempt_id: i64,
        stream: &str,
        offset: u64,
        limit: usize,
    ) -> io::Result<Option<DiagnosticPage>> {
        self.live_outputs.page(attempt_id, stream, offset, limit)
    }

    #[allow(dead_code, reason = "callback for the dispatcher diagnostic route")]
    pub(super) fn diagnostic_reader(
        &self,
    ) -> impl FnMut(i64, &str, u64, usize) -> io::Result<Option<DiagnosticPage>> + Send + 'static
    {
        let outputs = self.live_outputs.clone();
        move |attempt_id, stream, offset, limit| outputs.page(attempt_id, stream, offset, limit)
    }

    pub(super) fn stop_all(&self) {
        self.tasks.cancel_owner(&TaskOwner::Session("model".into()));
    }

    pub(super) async fn query(&self, request: Process) -> Result<Value, Box<dyn Error>> {
        let id = match &request {
            Process::Input(input) => {
                self.live_terminal(input.id)?.write(&input.text).await?;
                return Ok(json!({"status":"sent"}));
            }
            Process::Resize(size) => {
                self.live_terminal(size.id)?
                    .resize(size.rows, size.columns)?;
                return Ok(json!({"status":"resized"}));
            }
            Process::Status(id)
            | Process::Output(id)
            | Process::Wait(id, _)
            | Process::Stop(id) => *id,
        };
        let lookup = |id| {
            self.tasks.get(TaskId(id)).ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::NotFound,
                    "unknown process ID in this session",
                )
            })
        };
        let status_only = matches!(request, Process::Status(_));
        let task = lookup(id)?;
        if matches!(request, Process::Stop(_)) {
            return Ok(json!({"requested":task.cancel()}));
        }
        let task = if let Process::Wait(_, also) = request {
            use futures_util::{StreamExt, stream::FuturesUnordered};
            let mut pending = FuturesUnordered::new();
            for dependency in std::iter::once(id).chain(also) {
                let handle = lookup(dependency)?;
                pending.push(async move {
                    handle.wait().await;
                    handle
                });
            }
            pending
                .next()
                .await
                .ok_or_else(|| io::Error::other("missing dependency"))?
        } else {
            task
        };
        let id = task.id().0;
        let snapshot = task.snapshot();
        let mut output = crate::process::process_summary(id, &snapshot);
        if snapshot.outcome.is_none() {
            if let Some(attempt_id) = self
                .live_attempts
                .get(&id)
                .and_then(|attempt| attempt.get())
            {
                output["attempt_id"] = json!(attempt_id);
                if !status_only {
                    output["diagnostics"] = json!({"attempt_id": attempt_id});
                }
            }
            output["next"] = json!(BACKGROUND_HINT);
            if let Some(live) = self.output.get(&id) {
                output["progress"] = live.summary(!status_only);
            }
        }
        if status_only {
            return Ok(output);
        }
        match snapshot.outcome.as_deref() {
            Some(TaskOutcome::Completed(data) | TaskOutcome::Failed(data)) => {
                if let Some(fields) = data.as_object() {
                    for (key, value) in fields {
                        output[key.as_str()] = value.clone();
                    }
                }
            }
            None => {
                if let Some(terminal) = self.terminals.get(&id) {
                    output["terminal"] = terminal_output(terminal)?;
                }
            }
            _ => {}
        }
        Ok(output)
    }

    fn live_terminal(&self, id: usize) -> io::Result<&Terminal> {
        if let Some(task) = self.tasks.get(TaskId(id))
            && matches!(
                task.snapshot().status,
                agentor_tasks::TaskStatus::Queued | agentor_tasks::TaskStatus::Running
            )
            && let Some(terminal) = self.terminals.get(&id)
        {
            return Ok(terminal);
        }
        Err(io::Error::new(
            io::ErrorKind::NotFound,
            "no live terminal for this process ID",
        ))
    }
}

impl Drop for Processes {
    fn drop(&mut self) {
        self.stop_all();
    }
}

impl Processes {
    pub(super) async fn invoke(
        &mut self,
        call: &ToolCall,
        root: &Path,
        policy: PermissionPolicy,
        permissions: &PermissionRequests,
        cancellation: CancellationToken,
    ) -> Result<Value, Box<dyn Error>> {
        let name = call.name.as_str();
        let parsed = Command::parse(name, Value::Object(call.arguments.clone()))?;
        let (mut command, background, pty) = match &parsed {
            Command::Exec(args) => (
                LocalCommand::direct(
                    args.program.clone(),
                    args.args.iter().map(OsString::from).collect(),
                ),
                args.background,
                args.pty,
            ),
            Command::Shell(args) => (
                LocalCommand::shell_command(
                    args.shell.clone().map_or_else(default_shell, Ok)?,
                    shell_script(args.script.clone()),
                    args.pty,
                )
                .map_err(|_| {
                    io::Error::new(
                        io::ErrorKind::InvalidInput,
                        format!(
                            "unsupported shell executable; omit shell to use {}",
                            default_shell_name()
                        ),
                    )
                })?,
                args.background,
                args.pty,
            ),
        };
        if pty && cfg!(all(target_os = "linux", target_env = "musl")) {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "PTY is unavailable in Linux musl builds",
            )
            .into());
        }
        let execution = if pty {
            CommandExecution::Terminal
        } else if background {
            CommandExecution::Background
        } else {
            CommandExecution::Foreground
        };
        let test = crate::process::watchdog::is_test(&parsed);
        let output = command.monitor(test);
        let kind = command.action_kind();
        let scope = self.external_actions.clone();
        let tool_call_id = call.id.clone();
        let prepared = permissions.prepare_command(root.to_owned(), policy, command, execution)?;
        let command = prepared.authorize(&cancellation).await?;
        let begin = move || {
            scope
                .map(|scope| scope.begin(kind, execution, Some(tool_call_id)))
                .transpose()
        };
        if background || pty {
            self.output.retain(|id, _| {
                self.tasks
                    .get(TaskId(*id))
                    .is_some_and(|t| t.snapshot().outcome.is_none())
            });
            self.live_attempts
                .retain(|id, _| self.output.contains_key(id));
            let monitor = output.clone();
            let display_id = call.id.clone();
            let supervisor = self.supervisor.clone();
            let label = process_label(call);
            let mut info = TaskInfo {
                initiator: label.clone(),
                owner: TaskOwner::Session("model".into()),
                parent: None,
                workspace: root.to_owned(),
                kind: TaskKind::Process,
            };
            if pty {
                // Drain an opened PTY immediately, independently of queued pipes.
                info.kind = TaskKind::Tool;
                let attempt = begin()?;
                let terminal = match command
                    .open_terminal()
                    .await
                    .map_err(|error| io::Error::other(error.to_string()))
                {
                    Ok(terminal) => Arc::new(terminal),
                    Err(error) => {
                        finish(attempt, ExternalActionStatus::Failed, None).await?;
                        return Err(error.into());
                    }
                };
                let running = Arc::clone(&terminal);
                let (monitoring, started) = tokio::sync::oneshot::channel();
                let task = self.tasks.spawn(info, move |token| async move {
                    // Publish the ID only after the task reaches Running. A
                    // queued cancellation would skip the terminal cleanup.
                    let _ = monitoring.send(());
                    let op = supervisor.start("terminal",None,attempt.as_ref().map(ExternalActionAttempt::id));
                    op.attach(display_id, monitor.clone());
                    let stop = token.child_token();
                    let run = running.run_observed(stop.clone(), |bytes| monitor.observe(0, bytes));
                    tokio::pin!(run);
                    let outcome = tokio::select! {
                        biased;
                        result = &mut run => result,
                        () = token.cancelled() => run.await,
                        _ = monitor.deadline(), if test => {
                            stop.cancel();
                            run.await.map(|(reason,code)| (if reason == ExecTermination::Cancelled {ExecTermination::TimedOut} else {reason},code))
                        }
                    };
                    let status = outcome.as_ref().map_or(ExternalActionStatus::Failed, |&(termination, code)| {
                        ExternalActionStatus::from_termination(termination, code.map(i64::from), code == Some(0))
                    });
                    if let Err(error) = finish(attempt, status, monitor.reason()).await {
                        return failed(error);
                    }
                    match outcome {
                        Ok((termination, code)) => match terminal_output(&running) {
                            Ok(output) => finished(monitor.annotate(json!({"status":termination_name(termination),"exit_code":code,"success":termination == ExecTermination::Exited && code == Some(0),"terminal":output}))),
                            Err(error) => failed(error),
                        },
                        Err(error) => failed(error),
                    }
                });
                if let Some(register) = &self.registered {
                    register(task.clone(), label);
                }
                started.await.map_err(|_| {
                    io::Error::other("terminal monitor was interrupted; outcome unknown")
                })?;
                self.terminals.retain(|id, _| {
                    self.tasks
                        .get(TaskId(*id))
                        .is_some_and(|task| task.snapshot().outcome.is_none())
                });
                self.terminals.insert(task.id().0, terminal);
                output.bind(task.id().0);
                self.output.insert(task.id().0, output);
                return Ok(
                    json!({"status":"running","id":task.id().0,"pty":true,"next":BACKGROUND_HINT}),
                );
            }
            // A queued task has not journaled an attempt: only the running
            // body can publish its ID, without launching on queued cancellation.
            let live_outputs = self.live_outputs.clone();
            let live_attempt = Arc::new(OnceLock::new());
            let attempt_slot = live_attempt.clone();
            let task = self.tasks.spawn(info, move |token| async move {
                let attempt = match begin() {
                    Ok(attempt) => attempt,
                    Err(error) => return failed(error),
                };
                let op = supervisor.start(
                    if test { "test" } else { "process" },
                    None,
                    attempt.as_ref().map(ExternalActionAttempt::id),
                );
                op.attach(display_id, monitor.clone());
                let live = LiveCapture {
                    outputs: &live_outputs,
                    attempt: Some(&attempt_slot),
                };
                let (outcome, diagnostics) =
                    run_authorized_retained(command, token, attempt, Some(live)).await;
                match outcome {
                    Ok(outcome) => finished(
                        monitor.annotate(with_diagnostics(outcome_data(&outcome), diagnostics)),
                    ),
                    Err(error) => TaskOutcome::Failed(with_diagnostics(
                        json!({"status":"failed","success":false,"error":error.to_string()}),
                        diagnostics,
                    )),
                }
            });
            if let Some(register) = &self.registered {
                register(task.clone(), label);
            }
            output.bind(task.id().0);
            self.output.insert(task.id().0, output);
            self.live_attempts.insert(task.id().0, live_attempt);
            return Ok(json!({"status":"queued","id":task.id().0,"next":BACKGROUND_HINT}));
        }
        let attempt = begin()?;
        let op = self.supervisor.start(
            if test { "test" } else { name },
            None,
            attempt.as_ref().map(ExternalActionAttempt::id),
        );
        op.attach(call.id.clone(), output.clone());
        let live = LiveCapture {
            outputs: &self.live_outputs,
            attempt: None,
        };
        let (outcome, diagnostics) =
            run_authorized_retained(command, cancellation, attempt, Some(live)).await;
        Ok(output.annotate(with_diagnostics(outcome_data(&outcome?), diagnostics)))
    }
}

pub(super) fn with_diagnostics(
    mut output: Value,
    diagnostics: Option<crate::process::RetainedDiagnostics>,
) -> Value {
    if let Some(diagnostics) = diagnostics {
        let stream = |result| match result {
            Ok(crate::process::SavedStream { bytes, complete }) => {
                json!({"bytes": bytes, "complete": complete})
            }
            Err(error) => json!({"error": error}),
        };
        output["diagnostics"] = json!({"attempt_id": diagnostics.attempt_id, "stdout": stream(diagnostics.stdout), "stderr": stream(diagnostics.stderr)});
    }
    output
}

fn process_label(call: &ToolCall) -> String {
    let text = if let Some(script) = call.arguments.get("script").and_then(Value::as_str) {
        script
            .lines()
            .find(|line| !line.trim().is_empty())
            .unwrap_or("shell")
            .trim()
            .to_owned()
    } else {
        let program = call
            .arguments
            .get("program")
            .and_then(Value::as_str)
            .unwrap_or(&call.name);
        let program = program.rsplit(['/', '\\']).next().unwrap_or(program);
        let args = call
            .arguments
            .get("args")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str);
        std::iter::once(program)
            .chain(args)
            .collect::<Vec<_>>()
            .join(" ")
    };
    let mut chars = text
        .chars()
        .map(|ch| if ch.is_control() { ' ' } else { ch });
    let mut label: String = chars.by_ref().take(76).collect();
    if chars.next().is_some() {
        label.push('…');
    }
    label
}

fn failed(error: impl std::fmt::Display) -> TaskOutcome<Value, Value> {
    TaskOutcome::Failed(json!({"status":"failed","success":false,"error":error.to_string()}))
}

fn finished(data: Value) -> TaskOutcome<Value, Value> {
    if data["success"] == true {
        TaskOutcome::Completed(data)
    } else {
        TaskOutcome::Failed(data)
    }
}

async fn finish(
    attempt: Option<ExternalActionAttempt>,
    status: ExternalActionStatus,
    reason: Option<&str>,
) -> Result<(), crate::journal::ExternalActionError> {
    if let Some(mut attempt) = attempt {
        attempt.persist_command(status, reason).await?;
    }
    Ok(())
}

fn shell_script(script: String) -> OsString {
    // Apply before permission matching so approval always covers the exact script.
    // Windows PowerShell otherwise reads BOM-less files as ANSI and writes OEM bytes.
    #[cfg(windows)]
    let script = format!(
        "[Console]::OutputEncoding = $OutputEncoding = [Text.UTF8Encoding]::new($false); $PSDefaultParameterValues['Get-Content:Encoding']='utf8';\n{script}"
    );
    script.into()
}

fn default_shell() -> io::Result<PathBuf> {
    if cfg!(windows) {
        let root = std::env::var_os("SystemRoot")
            .map(PathBuf::from)
            .filter(|path| path.is_absolute())
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::NotFound,
                    "Windows PowerShell cannot be located: SystemRoot is missing or invalid",
                )
            })?;
        Ok(root.join("System32/WindowsPowerShell/v1.0/powershell.exe"))
    } else {
        Ok(PathBuf::from("/bin/sh"))
    }
}

fn outcome_data(outcome: &ExecOutcome) -> Value {
    json!({
        "status":termination_name(outcome.termination), "exit_code":outcome.status.and_then(|status|status.code()),
        "success":outcome.termination == ExecTermination::Exited && outcome.status.is_some_and(|status|status.success()),
        "elapsed_ms":outcome.elapsed.as_millis().min(u64::MAX as u128) as u64,
        "stdout":{"text":String::from_utf8_lossy(&outcome.stdout.bytes), "truncated":outcome.stdout.truncated,"reached_eof":outcome.stdout.reached_eof},
        "stderr":{"text":String::from_utf8_lossy(&outcome.stderr.bytes), "truncated":outcome.stderr.truncated,"reached_eof":outcome.stderr.reached_eof}
    })
}

fn termination_name(termination: ExecTermination) -> &'static str {
    match termination {
        ExecTermination::Exited => "exited",
        ExecTermination::Cancelled => "cancelled",
        ExecTermination::TimedOut => "timed_out",
    }
}

fn terminal_output(terminal: &Terminal) -> Result<Value, agentor_process::TerminalError> {
    let output = terminal.output()?;
    Ok(json!({"text":String::from_utf8_lossy(&output.bytes),"truncated":output.truncated}))
}

#[cfg(test)]
#[tokio::test]
async fn process_background_status_output_and_wait_agree() {
    let processes = Processes::default();
    let (send, receive) = tokio::sync::oneshot::channel();
    let task = processes.tasks.spawn(
        TaskInfo {
            initiator: "exec".into(),
            owner: TaskOwner::Session("model".into()),
            parent: None,
            workspace: Default::default(),
            kind: TaskKind::Process,
        },
        |_| async move {
            receive.await.unwrap();
            finished(json!({"status":"exited","exit_code":1,"success":false,"stderr":"details"}))
        },
    );
    let id = task.id().0;
    for query in [Process::Status(id), Process::Output(id)] {
        let live = processes.query(query).await.unwrap();
        assert!(matches!(
            live["status"].as_str(),
            Some("running" | "queued")
        ));
        assert!(live["elapsed_ms"].is_u64());
        assert!(live["next"].as_str().unwrap().contains("do not poll"));
    }
    send.send(()).unwrap();
    let waited = processes.query(Process::Wait(id, vec![])).await.unwrap();
    let status = processes.query(Process::Status(id)).await.unwrap();
    assert_eq!(status["status"], "exited");
    assert_eq!(status["exit_code"], 1);
    assert_eq!(status["success"], false);
    assert!(status.get("stderr").is_none());
    assert_eq!(waited["id"], id);
    assert_eq!(waited["stderr"], "details");
    assert_eq!(waited, processes.query(Process::Output(id)).await.unwrap());
}

#[cfg(all(test, unix))]
#[tokio::test]
async fn process_background_diagnostic_cursor_survives_failure_and_cancellation()
-> Result<(), Box<dyn Error>> {
    use agentor_core::{DeletionPolicy, PermissionMode, WorkspaceTrust};
    use agentor_workspace::WorkspaceRoot;
    use std::time::Duration;

    let directory = tempfile::tempdir()?;
    let root = directory.path().canonicalize()?;
    let database = root.join("sessions.db");
    let journal =
        crate::journal::Journal::open(database.clone(), "owner", WorkspaceRoot::new(&root)?)?;
    let foreign = crate::journal::Journal::open(database, "other", WorkspaceRoot::new(&root)?)?;
    let scope = journal.operation_scope();
    let mut processes = Processes::default();
    processes.set_external_actions(Some(scope.clone()));
    let policy = PermissionPolicy::new(
        PermissionMode::Bypass,
        DeletionPolicy::Deny,
        WorkspaceTrust::Undecided,
    );
    let permissions = PermissionRequests::default();

    for cancel in [false, true] {
        let gate = if cancel { "cancel-gate" } else { "fail-gate" };
        let script = format!(
            "printf before; while [ ! -f {gate} ]; do sleep 0.02; done; printf after; printf err >&2; exit 7"
        );
        let launch = processes
            .invoke(
                &ToolCall {
                    id: gate.into(),
                    name: "shell".into(),
                    arguments: serde_json::from_value(
                        json!({"script": script, "background": true}),
                    )?,
                },
                &root,
                policy,
                &permissions,
                CancellationToken::new(),
            )
            .await?;
        assert_eq!(launch["status"], "queued");
        assert!(launch.get("diagnostics").is_none());
        let id = launch["id"].as_u64().unwrap() as usize;
        let (attempt, offset) = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let live = processes.query(Process::Output(id)).await?;
                if let Some(attempt) = live["diagnostics"]["attempt_id"].as_i64()
                    && let Some((bytes, total, false)) =
                        processes.diagnostic_page(attempt, "stdout", 0, 64)?
                    && bytes == b"before"
                {
                    break Ok::<_, Box<dyn Error>>((attempt, total));
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await??;
        let mut observer = Processes::default();
        observer.set_external_actions(Some(foreign.operation_scope()));
        let mut observer_read = observer.diagnostic_reader();
        assert!(observer_read(attempt, "stdout", 0, 64)?.is_none());
        assert!(scope.diagnostic_page(attempt, "stdout", 0, 64)?.is_none());
        // A turn/goal scope refresh does not reset the owner's live registry.
        processes.set_external_actions(Some(scope.clone().without_goal()));
        assert_eq!(
            processes.diagnostic_page(attempt, "stdout", offset, 64)?,
            Some((vec![], offset, false))
        );
        if cancel {
            assert_eq!(processes.query(Process::Stop(id)).await?["requested"], true);
        } else {
            std::fs::write(root.join(gate), "go")?;
        }
        let finished = tokio::time::timeout(
            Duration::from_secs(5),
            processes.query(Process::Wait(id, vec![])),
        )
        .await??;
        assert_eq!(finished["diagnostics"]["attempt_id"], attempt);
        assert!(
            processes
                .diagnostic_page(attempt, "stdout", offset, 64)?
                .is_none()
        );
        let (page, total, _) = scope
            .diagnostic_page(attempt, "stdout", offset, 64)?
            .unwrap();
        if cancel {
            assert_eq!(finished["status"], "cancelled");
            assert!(page.is_empty());
            assert_eq!(total, offset);
        } else {
            assert_eq!(finished["exit_code"], 7);
            assert_eq!(page, b"after");
            assert_eq!(total, offset + 5);
            assert_eq!(
                scope.diagnostic_page(attempt, "stderr", 0, 64)?,
                Some((b"err".to_vec(), 3, true))
            );
        }
    }
    Ok(())
}
