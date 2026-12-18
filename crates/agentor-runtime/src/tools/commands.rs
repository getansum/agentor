use std::{
    collections::BTreeMap,
    error::Error,
    ffi::OsString,
    io,
    path::{Path, PathBuf},
    sync::Arc,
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
    process::{ExecOutcome, ExecTermination, LocalCommand, run_authorized_retained},
    tasks::{ProcessRegistry, ProcessTask},
};

pub(super) fn available(policy: PermissionPolicy) -> bool {
    !matches!(
        LocalCommand::permission(policy),
        PermissionDecision::Deny(_)
    )
}

pub(super) struct Processes {
    pub(super) tasks: ProcessRegistry,
    pub(super) registered: Option<Box<dyn Fn(ProcessTask, String) + Send + Sync>>,
    terminals: BTreeMap<usize, Arc<Terminal>>,
    external_actions: Option<ExternalActions>,
}

impl Default for Processes {
    fn default() -> Self {
        Self {
            registered: None,
            tasks: Arc::new(TaskRegistry::new([(
                TaskKind::Process,
                const { std::num::NonZeroU16::new(4).unwrap() },
            )])),
            terminals: BTreeMap::new(),
            external_actions: None,
        }
    }
}

impl Processes {
    pub(super) fn set_external_actions(&mut self, scope: Option<ExternalActions>) {
        self.external_actions = scope;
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
        let task = lookup(id)?;
        if matches!(request, Process::Stop(_)) {
            return Ok(json!({"requested":task.cancel()}));
        }
        let snapshot = task.snapshot();
        if matches!(request, Process::Status(_)) {
            return Ok(json!({"status":format!("{:?}",snapshot.status)}));
        }
        let waiting = matches!(request, Process::Wait(..));
        let (id, result) = if let Process::Wait(_, also) = request {
            use futures_util::{StreamExt, stream::FuturesUnordered};
            let mut pending = FuturesUnordered::new();
            for dependency in std::iter::once(id).chain(also) {
                let handle = lookup(dependency)?;
                pending.push(async move { (dependency, Some(handle.wait().await)) });
            }
            pending
                .next()
                .await
                .ok_or_else(|| io::Error::other("missing dependency"))?
        } else {
            (id, snapshot.outcome)
        };
        let mut output = match result.as_deref() {
            Some(TaskOutcome::Completed(outcome) | TaskOutcome::Failed(outcome)) => outcome.clone(),
            Some(TaskOutcome::Cancelled) => json!({"status":"cancelled"}),
            Some(TaskOutcome::Interrupted) => json!({"status":"interrupted"}),
            None => {
                let mut value = json!({"status":format!("{:?}",snapshot.status)});
                if let Some(terminal) = self.terminals.get(&id) {
                    value["terminal"] = terminal_output(terminal)?;
                }
                value
            }
        };
        if waiting {
            output["id"] = json!(id);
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
        mailbox: Option<&crate::agents::AgentMailbox>,
        policy: PermissionPolicy,
        permissions: &PermissionRequests,
        cancellation: CancellationToken,
    ) -> Result<Value, Box<dyn Error>> {
        let name = call.name.as_str();
        let parsed = Command::parse(name, Value::Object(call.arguments.clone()))?;
        let (command, background, pty, check, worker, invocation) = match &parsed {
            Command::Exec(args) => (
                LocalCommand::direct(
                    args.program.clone(),
                    args.args.iter().map(OsString::from).collect(),
                ),
                args.background,
                args.pty,
                args.check.as_deref(),
                args.check_worker.as_deref(),
                crate::coordination::CheckInvocation::Exec(&args.program, &args.args),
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
                args.check.as_deref(),
                args.check_worker.as_deref(),
                crate::coordination::CheckInvocation::Shell(args.shell.as_deref(), &args.script),
            ),
        };
        if (check.is_some() && (background || pty)) || (worker.is_some() && check.is_none()) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "checks require foreground execution; check_worker requires check",
            )
            .into());
        }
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
        let kind = command.action_kind();
        let scope = self.external_actions.clone();
        let tool_call_id = call.id.clone();
        let checked = check
            .map(|name| {
                let scope = scope
                    .as_ref()
                    .ok_or("project checks require a saved operation journal")?;
                crate::coordination::project_check(
                    scope, root, mailbox, name, worker, invocation, &command,
                )
            })
            .transpose()?;
        let named = checked.is_some();
        let prepared = permissions.prepare_command(root.to_owned(), policy, command, execution)?;
        let command = prepared.authorize(&cancellation).await?;
        if let (Some(scope), Some(check)) = (&scope, &checked) {
            // Approval can take arbitrarily long. Do not run a command against
            // a different contract or inputs than those announced in its intent.
            check.validate_inputs(scope.workspace_root())?;
        }
        let begin = move || {
            scope
                .map(|scope| scope.begin_checked(kind, execution, Some(tool_call_id), checked))
                .transpose()
        };
        if background || pty {
            let label = process_label(call);
            let mut info = TaskInfo {
                initiator: name.to_owned(),
                owner: TaskOwner::Session("model".into()),
                parent: None,
                workspace: root.to_owned(),
                kind: TaskKind::Process,
            };
            if pty {
                // Drain an opened PTY immediately, independently of queued pipes.
                info.kind = TaskKind::Tool;
                let attempt = begin()?;
                let terminal = match command.open_terminal().await {
                    Ok(terminal) => Arc::new(terminal),
                    Err(error) => {
                        finish(attempt, ExternalActionStatus::Failed)?;
                        return Err(error);
                    }
                };
                let running = Arc::clone(&terminal);
                let (monitoring, started) = tokio::sync::oneshot::channel();
                let task = self.tasks.spawn(info, |token| async move {
                    // Publish the ID only after the task reaches Running. A
                    // queued cancellation would skip the terminal cleanup.
                    let _ = monitoring.send(());
                    let outcome = running.run(token).await;
                    let status = outcome.as_ref().map_or(ExternalActionStatus::Failed, |&(termination, code)| {
                        ExternalActionStatus::from_termination(termination, code.map(i64::from), code == Some(0))
                    });
                    if let Err(error) = finish(attempt, status) {
                        return failed(error);
                    }
                    match outcome {
                        Ok((termination, code)) => match terminal_output(&running) {
                            Ok(output) => finished(json!({"status":termination_name(termination),"exit_code":code,"success":termination == ExecTermination::Exited && code == Some(0),"terminal":output})),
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
                return Ok(json!({"status":"started","id":task.id().0,"pty":true}));
            }
            let task = self.tasks.spawn(info, |token| async move {
                let attempt = match begin() {
                    Ok(attempt) => attempt,
                    Err(error) => return failed(error),
                };
                let (outcome, diagnostics) = run_authorized_retained(command, token, attempt).await;
                match outcome {
                    Ok(outcome) => finished(with_diagnostics(outcome_data(&outcome), diagnostics)),
                    Err(error) => TaskOutcome::Failed(with_diagnostics(
                        json!({"status":"failed","success":false,"error":error.to_string()}),
                        diagnostics,
                    )),
                }
            });
            if let Some(register) = &self.registered {
                register(task.clone(), label);
            }
            return Ok(
                json!({"status":"queued","id":task.id().0,"next":"Continue independent work. When blocked use process_wait with id and optionally also:[other pending ids]."}),
            );
        }
        let attempt = begin()?;
        let check_id = if named {
            attempt.as_ref().map(ExternalActionAttempt::id)
        } else {
            None
        };
        let (outcome, diagnostics) = run_authorized_retained(command, cancellation, attempt).await;
        let mut result = with_diagnostics(outcome_data(&outcome?), diagnostics);
        if let Some(id) = check_id {
            result["check_id"] = json!(id);
        }
        Ok(result)
    }
}

pub(super) fn with_diagnostics(
    mut output: Value,
    diagnostics: Option<crate::process::RetainedDiagnostics>,
) -> Value {
    if let Some(diagnostics) = diagnostics {
        let stream = |result| match result {
            Ok(bytes) => json!({"bytes": bytes}),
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

fn finish(
    attempt: Option<ExternalActionAttempt>,
    status: ExternalActionStatus,
) -> Result<(), crate::journal::ExternalActionError> {
    if let Some(attempt) = attempt {
        attempt.finish(status)?;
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
