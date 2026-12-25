use std::{
    collections::BTreeMap,
    error::Error,
    ffi::OsString,
    io,
    path::{Path, PathBuf},
    sync::{Arc, LazyLock, OnceLock, Weak},
};

use agentor_core::{PermissionDecision, PermissionPolicy};
use agentor_model::{CancellationToken, ToolCall};
use agentor_process::Terminal;
use agentor_protocol::CommandExecution;
use agentor_tasks::{TaskId, TaskInfo, TaskKind, TaskOutcome, TaskOwner, TaskRegistry};
use agentor_tools::builtin::commands::{Command, Process, default_shell_name};
use serde_json::{Value, json};
use tokio::sync::{Semaphore, SemaphorePermit};

use agentor_executor::command::{
    DiagnosticPage, ExecOutcome, ExecTermination, LiveCapture, LiveOutputs, LocalCommand,
    action_status_from_termination, run_authorized_retained,
};
use agentor_executor::permissions::PermissionRequests;
use agentor_session_store::{
    AttemptNumber, ExternalActionAttempt, ExternalActionStatus, ExternalActions,
};

use super::{ProcessRegistry, ProcessTask};

pub(super) fn available(policy: PermissionPolicy) -> bool {
    !matches!(
        LocalCommand::permission(policy),
        PermissionDecision::Deny(_)
    )
}

/// Sent once, with the result of the launch.
const BACKGROUND_HINT: &str = "Completion appears in turn context; do not poll. When blocked, use process_wait with id and optionally also:[other ids].";

const MAX_BACKGROUND_COMMANDS: usize = 4;
static BACKGROUND_SLOTS: LazyLock<Arc<Semaphore>> =
    LazyLock::new(|| Arc::new(Semaphore::new(MAX_BACKGROUND_COMMANDS)));
const MAX_TERMINALS: usize = 4;
static TERMINAL_SLOTS: Semaphore = Semaphore::const_new(MAX_TERMINALS);

struct LiveTerminal {
    terminal: Terminal,
    _slot: SemaphorePermit<'static>,
}

pub(super) struct Processes {
    pub(super) supervisor: agentor_executor::supervisor::Supervisor,
    output: BTreeMap<usize, agentor_executor::command::watchdog::Output>,
    pub(super) tasks: ProcessRegistry,
    pub(super) registered: Option<Box<dyn Fn(ProcessTask, String) + Send + Sync>>,
    terminals: BTreeMap<usize, Weak<LiveTerminal>>,
    live_outputs: LiveOutputs,
    live_attempts: BTreeMap<usize, Arc<OnceLock<AttemptNumber>>>,
    external_actions: Option<ExternalActions>,
}

impl Default for Processes {
    fn default() -> Self {
        Self {
            registered: None,
            supervisor: Default::default(),
            output: BTreeMap::new(),
            tasks: Arc::new(TaskRegistry::with_shared_limits([(
                TaskKind::Process,
                Arc::clone(&BACKGROUND_SLOTS),
            )])),
            terminals: BTreeMap::new(),
            live_outputs: LiveOutputs::default(),
            live_attempts: BTreeMap::new(),
            external_actions: None,
        }
    }
}

impl Processes {
    pub(super) fn live_output(
        &self,
        id: usize,
    ) -> Option<&agentor_executor::command::watchdog::Output> {
        self.output.get(&id)
    }

    pub(super) fn set_external_actions(&mut self, scope: Option<ExternalActions>) {
        if !self
            .external_actions
            .as_ref()
            .zip(scope.as_ref())
            .is_some_and(|(old, new)| old.same_owner(new))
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
        attempt_id: AttemptNumber,
        stream: &str,
        offset: u64,
        limit: usize,
    ) -> io::Result<Option<DiagnosticPage>> {
        self.live_outputs.page(attempt_id, stream, offset, limit)
    }

    #[allow(dead_code, reason = "callback for the dispatcher diagnostic route")]
    pub(super) fn diagnostic_reader(
        &self,
    ) -> impl FnMut(AttemptNumber, &str, u64, usize) -> io::Result<Option<DiagnosticPage>> + Send + 'static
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
                self.live_terminal(input.id)?
                    .terminal
                    .write(&input.text)
                    .await?;
                return Ok(json!({"status":"sent"}));
            }
            Process::Resize(size) => {
                self.live_terminal(size.id)?
                    .terminal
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
        let mut output = agentor_executor::command::process_summary(id, &snapshot);
        if snapshot.outcome.is_none() {
            if let Some(attempt_id) = self
                .live_attempts
                .get(&id)
                .and_then(|attempt| attempt.get())
            {
                output["attempt_id"] = json!(attempt_id);
                if !status_only && !self.terminals.contains_key(&id) {
                    output["diagnostics"] = json!({"attempt_id": attempt_id});
                }
            }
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
                if let Some(terminal) = self.terminals.get(&id).and_then(Weak::upgrade) {
                    output["terminal"] = terminal_output(&terminal.terminal)?;
                }
            }
            _ => {}
        }
        Ok(output)
    }

    fn live_terminal(&self, id: usize) -> io::Result<Arc<LiveTerminal>> {
        if let Some(task) = self.tasks.get(TaskId(id))
            && matches!(
                task.snapshot().status,
                agentor_tasks::TaskStatus::Queued | agentor_tasks::TaskStatus::Running
            )
            && let Some(terminal) = self.terminals.get(&id).and_then(Weak::upgrade)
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
        let shell = matches!(&parsed, Command::Shell(_));
        let test = agentor_executor::command::watchdog::is_test(&parsed);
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
            let info = TaskInfo {
                initiator: label.clone(),
                owner: TaskOwner::Session("model".into()),
                parent: None,
                workspace: root.to_owned(),
                kind: TaskKind::Process,
            };
            if pty {
                // A PTY needs an ID for input and cancellation. Never queue
                // it behind running terminals or behind ordinary commands.
                let slot = TERMINAL_SLOTS.try_acquire().map_err(|_| {
                    io::Error::new(
                        io::ErrorKind::WouldBlock,
                        "terminal busy: all PTY slots are in use",
                    )
                })?;
                let attempt = begin()?;
                let attempt_id = attempt.as_ref().map(ExternalActionAttempt::number);
                let terminal = match command
                    .open_terminal()
                    .await
                    .map_err(|error| io::Error::other(error.to_string()))
                {
                    Ok(terminal) => Arc::new(LiveTerminal {
                        terminal,
                        _slot: slot,
                    }),
                    Err(error) => {
                        finish(attempt, ExternalActionStatus::Failed, None).await?;
                        return Err(error.into());
                    }
                };
                self.terminals
                    .retain(|_, terminal| terminal.strong_count() != 0);
                let live = Arc::downgrade(&terminal);
                let execution = self.tasks.register(info);
                let task = execution.handle().clone();
                let control = task.clone();
                // There is no queue: publish Running before registering the
                // task with external observers that can request cancellation.
                let _ = execution.start();
                drop(tokio::spawn(async move {
                    let op = supervisor.start(
                        "terminal",
                        None,
                        attempt.as_ref().map(ExternalActionAttempt::number),
                    );
                    op.attach(display_id, monitor.clone());
                    let outcome = {
                        let stop = CancellationToken::new();
                        let run = terminal
                            .terminal
                            .run_observed(stop.clone(), |bytes| monitor.observe(0, bytes));
                        tokio::pin!(run);
                        tokio::select! {
                            biased;
                            result = &mut run => result,
                            () = control.cancellation_requested() => {
                                stop.cancel();
                                run.await
                            }
                            _ = monitor.deadline(), if test => {
                                stop.cancel();
                                run.await.map(|(reason, code)| (if reason == ExecTermination::Cancelled {ExecTermination::TimedOut} else {reason}, code))
                            }
                        }
                    };
                    let status = outcome.as_ref().map_or(
                        ExternalActionStatus::Failed,
                        |&(termination, code)| {
                            action_status_from_termination(
                                termination,
                                code.map(i64::from),
                                code == Some(0),
                            )
                        },
                    );
                    let mut data = match outcome {
                        Ok((termination, code)) => match terminal_output(&terminal.terminal) {
                            Ok(output) => {
                                json!({"status":termination_name(termination),"exit_code":code,"success":termination == ExecTermination::Exited && code == Some(0),"terminal":output})
                            }
                            Err(error) => failure_data(error),
                        },
                        Err(error) => failure_data(error),
                    };
                    if let Some(id) = attempt_id {
                        data["attempt_id"] = json!(id);
                    }
                    // Final output is copied, so release the backend (and its
                    // slot) before recording and publishing the outcome.
                    drop(terminal);
                    let result = match finish(attempt, status, monitor.reason()).await {
                        Ok(()) => finished(monitor.annotate(data)),
                        Err(error) => failed(error),
                    };
                    execution.finish(result);
                }));
                if let Some(register) = &self.registered {
                    register(task.clone(), label);
                }
                self.terminals.insert(task.id().0, live);
                output.bind(task.id().0);
                self.output.insert(task.id().0, output);
                let mut result =
                    json!({"status":"running","id":task.id().0,"pty":true,"next":BACKGROUND_HINT});
                if let Some(id) = attempt_id {
                    self.live_attempts
                        .insert(task.id().0, Arc::new(OnceLock::from(id)));
                    result["attempt_id"] = json!(id);
                }
                return Ok(result);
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
                    attempt.as_ref().map(ExternalActionAttempt::number),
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
                        monitor
                            .annotate(with_diagnostics(outcome_data(&outcome, shell), diagnostics)),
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
            attempt.as_ref().map(ExternalActionAttempt::number),
        );
        op.attach(call.id.clone(), output.clone());
        let live = LiveCapture {
            outputs: &self.live_outputs,
            attempt: None,
        };
        let (outcome, diagnostics) =
            run_authorized_retained(command, cancellation, attempt, Some(live)).await;
        Ok(output.annotate(with_diagnostics(
            outcome_data(&outcome?, shell),
            diagnostics,
        )))
    }
}

pub(super) fn with_diagnostics(
    mut output: Value,
    diagnostics: Option<agentor_executor::command::RetainedDiagnostics>,
) -> Value {
    if let Some(diagnostics) = diagnostics {
        let stream = |result| match result {
            Ok(agentor_executor::command::SavedStream { bytes, complete }) => {
                json!({"bytes": bytes, "complete": complete})
            }
            Err(error) => json!({"error": error}),
        };
        output["attempt_id"] = json!(diagnostics.attempt_id);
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
    TaskOutcome::Failed(failure_data(error))
}

fn failure_data(error: impl std::fmt::Display) -> Value {
    json!({"status":"failed","success":false,"error":error.to_string()})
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
) -> Result<(), agentor_session_store::ExternalActionError> {
    if let Some(attempt) = attempt {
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

fn outcome_data(outcome: &ExecOutcome, shell: bool) -> Value {
    let mut data = json!({
        "status":termination_name(outcome.termination), "exit_code":outcome.status.and_then(|status|status.code()),
        "success":outcome.termination == ExecTermination::Exited && outcome.status.is_some_and(|status|status.success()),
        "elapsed_ms":outcome.elapsed.as_millis().min(u64::MAX as u128) as u64,
        "stdout":{"text":String::from_utf8_lossy(&outcome.stdout.bytes), "truncated":outcome.stdout.truncated,"reached_eof":outcome.stdout.reached_eof},
        "stderr":{"text":String::from_utf8_lossy(&outcome.stderr.bytes), "truncated":outcome.stderr.truncated,"reached_eof":outcome.stderr.reached_eof}
    });
    // A script or child can also return 127 explicitly; treat it as a lead, not proof.
    if cfg!(unix) && shell && data["status"] == "exited" && data["exit_code"] == 127 {
        data["hint"] = json!(
            "Exit 127 can mean a command was not found. Check stderr. If missing, verify the executable in the same shell with command -v or confirm an absolute path. Do not rerun the unchanged script while the command is missing; use an available check or report the blocker. Earlier script steps may already have run."
        );
    }
    data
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
        assert!(live.get("next").is_none());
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
async fn shell_exit_127_guides_recovery_without_retry() -> Result<(), Box<dyn Error>> {
    use agentor_core::{DeletionPolicy, PermissionMode, WorkspaceTrust};

    let directory = tempfile::tempdir()?;
    let root = directory.path().canonicalize()?;
    let permissions = PermissionRequests::default();
    let policy = PermissionPolicy::new(
        PermissionMode::Bypass,
        DeletionPolicy::Deny,
        WorkspaceTrust::Undecided,
    );
    let mut processes = Processes::default();
    for background in [false, true] {
        let count = if background {
            "background"
        } else {
            "foreground"
        };
        let script = format!("printf x >> {count}; ./nonexistent-test-command");
        let result = processes
            .invoke(
                &ToolCall {
                    id: count.into(),
                    name: "shell".into(),
                    arguments: serde_json::from_value(
                        json!({"script":script,"background":background}),
                    )?,
                },
                &root,
                policy,
                &permissions,
                CancellationToken::new(),
            )
            .await?;
        let result = if background {
            let id = result["id"].as_u64().unwrap() as usize;
            processes.query(Process::Wait(id, vec![])).await?
        } else {
            result
        };
        assert_eq!(result["exit_code"], 127);
        assert_eq!(result["success"], false);
        assert!(result["hint"].as_str().unwrap().contains("Do not rerun"));
        assert_eq!(std::fs::read(root.join(count))?, b"x");
    }
    Ok(())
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
    let store = agentor_session_store::SharedEnvironment::new(
        agentor_storage::EnvironmentRoot::at(directory.path().join("environment")).initialize()?,
    );
    let session = |id: &str| -> Result<ExternalActions, Box<dyn Error>> {
        Ok(ExternalActions::new(
            agentor_session_store::SessionTape::in_workspace(
                store.clone(),
                &agentor_storage::SessionId::new(id)?,
                &WorkspaceRoot::new(&root)?,
                agentor_storage::GitContext::None,
            )?,
        ))
    };
    let scope = session("owner")?;
    let foreign = session("other")?;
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
        observer.set_external_actions(Some(foreign.clone()));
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
        assert_eq!(finished["attempt_id"], attempt);
        assert_eq!(
            processes.query(Process::Status(id)).await?["attempt_id"],
            attempt
        );
        assert_eq!(
            processes.query(Process::Output(id)).await?["attempt_id"],
            attempt
        );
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

#[cfg(test)]
#[tokio::test]
async fn background_queue_is_shared_by_separate_dispatchers() -> Result<(), Box<dyn Error>> {
    let deadline = std::time::Duration::from_secs(8);
    let first = Processes::default();
    let second = Processes::default();
    let slots = tokio::time::timeout(
        deadline,
        BACKGROUND_SLOTS
            .clone()
            .acquire_many_owned(MAX_BACKGROUND_COMMANDS as u32),
    )
    .await??;
    for processes in [&first, &second] {
        let task = processes.tasks.spawn(
            TaskInfo {
                initiator: "test".into(),
                owner: TaskOwner::Session("model".into()),
                parent: None,
                workspace: Default::default(),
                kind: TaskKind::Process,
            },
            |_| async { panic!("queued command started before admission") },
        );
        tokio::task::yield_now().await;
        assert_eq!(task.snapshot().status, agentor_tasks::TaskStatus::Queued);
        assert!(task.cancel());
        assert!(matches!(
            tokio::time::timeout(deadline, task.wait()).await?.as_ref(),
            TaskOutcome::Cancelled
        ));
    }
    drop(slots);
    Ok(())
}

#[cfg(all(test, unix, not(all(target_os = "linux", target_env = "musl"))))]
#[tokio::test]
async fn terminal_slots_are_shared_and_release_without_another_launch() -> Result<(), Box<dyn Error>>
{
    let _serial = super::TERMINAL_TESTS.lock().await;
    use agentor_core::{DeletionPolicy, PermissionMode, WorkspaceTrust};
    use std::time::Duration;

    let launch = |script| ToolCall {
        id: "pty".into(),
        name: "shell".into(),
        arguments: serde_json::from_value(json!({"script":script,"pty":true})).unwrap(),
    };
    let directory = tempfile::tempdir()?;
    let root = directory.path().canonicalize()?;
    let policy = PermissionPolicy::new(
        PermissionMode::Bypass,
        DeletionPolicy::Deny,
        WorkspaceTrust::Undecided,
    );
    let permissions = PermissionRequests::default();
    let cancel = CancellationToken::new();
    let deadline = Duration::from_secs(8);
    let mut first = Processes::default();
    let mut second = Processes::default();
    let mut ids = vec![];
    for _ in 0..MAX_TERMINALS {
        let started = tokio::time::timeout(
            deadline,
            first.invoke(
                &launch("read line; printf 'finished:%s' \"$line\""),
                &root,
                policy,
                &permissions,
                cancel.clone(),
            ),
        )
        .await??;
        ids.push(started["id"].as_u64().unwrap() as usize);
    }
    let busy = tokio::time::timeout(
        deadline,
        second.invoke(
            &launch("exit 19"),
            &root,
            policy,
            &permissions,
            cancel.clone(),
        ),
    )
    .await?
    .unwrap_err();
    assert_eq!(
        busy.downcast_ref::<io::Error>().unwrap().kind(),
        io::ErrorKind::WouldBlock
    );
    assert!(second.tasks.list().is_empty());

    let id = ids.pop().unwrap();
    assert_eq!(
        first
            .query(Process::Input(agentor_tools::builtin::commands::Input {
                id,
                text: "hello\n".into(),
            }))
            .await?["status"],
        "sent"
    );
    let completed =
        tokio::time::timeout(deadline, first.query(Process::Wait(id, vec![]))).await??;
    assert_eq!(completed["success"], true);
    assert!(
        completed["terminal"]["text"]
            .as_str()
            .unwrap()
            .contains("finished:hello")
    );
    assert!(
        first.terminals[&id].upgrade().is_none(),
        "the session still owns the backend"
    );
    assert_eq!(first.query(Process::Output(id)).await?, completed);

    let restarted = tokio::time::timeout(
        deadline,
        second.invoke(&launch("exit 19"), &root, policy, &permissions, cancel),
    )
    .await??;
    let restarted = restarted["id"].as_u64().unwrap() as usize;
    let result =
        tokio::time::timeout(deadline, second.query(Process::Wait(restarted, vec![]))).await??;
    assert_eq!(result["exit_code"], 19);

    for id in ids {
        assert_eq!(first.query(Process::Stop(id)).await?["requested"], true);
        let result =
            tokio::time::timeout(deadline, first.query(Process::Wait(id, vec![]))).await??;
        assert_eq!(result["status"], "cancelled");
        assert!(first.terminals[&id].upgrade().is_none());
    }
    Ok(())
}
