use std::{
    error::Error,
    io::{self, Write},
    path::Path,
};

use agentor_protocol::{AnswerQuestion, CommandResult, FinishReason, SessionCommand, SessionPhase};
use agentor_runtime::Workspace;
use agentor_runtime::tasks::{TaskKey, TaskType};
use agentor_runtime::{RuntimeError, SessionHandle};
use agentor_tui::{PromptInput, PromptLine, TerminalEvent, TerminalRenderer, TerminalState};

#[cfg(test)]
mod tests;

mod activity;
mod agent_commands;
mod background_prompt;
mod background_turn;
mod commands;
mod compaction;
mod compaction_commands;
mod context;
mod foreground_turn;
mod goal;
mod help;
mod memory;
mod mode;
mod pending_input;
mod permission_prompt;
mod question;
mod recap;
mod sessions;
mod task_commands;
mod team;
mod tool_progress;
mod trust;
mod workflow_runs;

/// Dropping a wait only detaches its observer. The task retains its own token.
async fn wait_or_interrupt<T>(wait: impl Future<Output = T>) -> io::Result<Option<T>> {
    tokio::select! {
        biased;
        result = wait => Ok(Some(result)),
        signal = tokio::signal::ctrl_c() => { signal?; Ok(None) }
    }
}

pub(crate) use workflow_runs::snapshot::initialize as initialize_workflow_snapshot;
pub(crate) use workflow_runs::snapshot::inspect as inspect_workflow_snapshot;
pub(crate) use workflow_runs::snapshot::ready as ready_workflow_snapshot;
pub(crate) use workflow_runs::snapshot::step_status as workflow_snapshot_step_status;

#[cfg(test)]
use agentor_runtime::file_operations::FileHistory;
pub(crate) use memory::MemoryView;

pub(crate) struct AgentSettings<'a> {
    pub(crate) home: Option<&'a Path>,
    pub(crate) config: Option<&'a Path>,
    pub(crate) sessions: Option<agentor_runtime::interactive::InteractiveSessions>,
}

#[cfg(test)]
pub(crate) async fn run_session(
    session: SessionHandle,
    workspace: &Workspace,
    model: &str,
    input: impl PromptInput,
    output: impl Write + Send,
    memory: Option<&mut MemoryView>,
) -> Result<(), Box<dyn Error>> {
    run_configured_session(
        session,
        workspace,
        model,
        input,
        output,
        memory,
        AgentSettings {
            home: None,
            config: None,
            sessions: None,
        },
    )
    .await
}

pub(crate) async fn run_configured_session(
    session: SessionHandle,
    workspace: &Workspace,
    model: &str,
    input: impl PromptInput,
    output: impl Write + Send,
    memory: Option<&mut MemoryView>,
    mut agents: AgentSettings<'_>,
) -> Result<(), Box<dyn Error>> {
    let notices = activity::Notices::default();
    let mut turns = background_turn::BackgroundTurns::new(notices.clone());
    let result = run_loop(
        session.clone(),
        workspace,
        model,
        (input, output),
        memory,
        &mut agents,
        (&mut turns, notices),
    )
    .await;
    let mut owners: Vec<_> = agents
        .sessions
        .as_ref()
        .map_or_else(Vec::new, |sessions| sessions.open_sessions());
    if owners.is_empty() {
        owners.push(session);
    }
    let shutdown = SessionHandle::shutdown_tasks(&owners, std::time::Duration::from_secs(5)).await;
    let _ = tokio::time::timeout(std::time::Duration::from_secs(1), turns.stop_all()).await;
    result
        .and_then(|()| shutdown.map_err(Into::into))
        .map_err(|error| -> Box<dyn Error> {
            match error.downcast::<RuntimeError>() {
                Ok(runtime_error) => match *runtime_error {
                    RuntimeError::Persistence(error) => io::Error::other(error).into(),
                    _ => runtime_error,
                },
                Err(error) => error,
            }
        })
}

async fn run_loop(
    mut session: SessionHandle,
    workspace: &Workspace,
    model: &str,
    (mut input, mut output): (impl PromptInput, impl Write + Send),
    mut memory: Option<&mut MemoryView>,
    agents: &mut AgentSettings<'_>,
    (turns, notices): (&mut background_turn::BackgroundTurns, activity::Notices),
) -> Result<(), Box<dyn Error>> {
    let mut model = model.to_owned();
    let interactive = input.is_interactive();
    let status = input.status();
    if interactive {
        let root = workspace.root();
        let project = root
            .file_name()
            .unwrap_or(root.as_os_str())
            .to_string_lossy();
        let label = agents
            .sessions
            .as_ref()
            .map(|s| s.current())
            .map(|e| format!(" · #{} {}", e.number, e.title))
            .unwrap_or_default();
        TerminalRenderer::new(&mut output).render(TerminalEvent::TextDelta(&format!(
            "agentor · {project}{label} · {} · {}\n",
            model,
            mode::name(session.permission_policy()?.mode()),
        )))?;
        trust::show(&session, agents.sessions.as_ref(), &mut output)?;
        recap::show(&session, &mut output, status.as_ref())?;
    }
    let coordination = session.coordination();
    let mut team = team::TeamBoard::new(coordination.team());
    let mut background_agents = agent_commands::AgentCommands::new(coordination);
    let mut activity = status.as_ref().map(|status| {
        activity::Activity::watch(
            &session,
            agents.sessions.as_ref(),
            status.clone(),
            notices.clone(),
        )
    });
    let mut instance = session.snapshot().instance_id;
    let mut announce_wait = interactive && status.is_none();
    let mut redirect = None;
    loop {
        if let Some(status) = &status {
            let mode = match session.permission_policy() {
                Ok(policy) => mode::name(policy.mode()),
                Err(RuntimeError::Busy) => "session busy",
                Err(error) => return Err(error.into()),
            };
            status.configure(&model, mode)?;
            if let Ok((window, report)) = session.context_status() {
                status.context_usage(context::status_label(window, report))?;
            }
        } else {
            for notice in notices.drain() {
                TerminalRenderer::new(&mut output).render(TerminalEvent::Result(&notice))?;
            }
        }
        let phase = session.phase();
        let pending = session.pending_input();
        input.select_chat(agents.sessions.as_ref().map_or(0, |s| s.current().number));
        if let Some(status) = &status {
            pending_input::display(pending, status)?;
        }
        let detached_question = turns.owns_question(instance, &phase);
        let turn_owner = (
            instance,
            agents
                .sessions
                .as_ref()
                .map(|manager| manager.current().number),
        );
        let next = if let Some(text) = redirect.take() {
            Some(text)
        } else if matches!(phase, SessionPhase::Idle) && !turns.running(instance) {
            pending.take_next()?.map(|message| message.text)
        } else {
            None
        };
        let command = match (next, phase) {
            (Some(message), _) => {
                if let Some(status) = &status {
                    status.restore_prompt(&message)?;
                }
                SessionCommand::Send(message)
            }
            (_, SessionPhase::WaitingForAnswer(question)) if !detached_question => {
                if let Some(status) = &status {
                    status.activity(TerminalState::WaitingForAnswer, None)?;
                }
                let Some(answer) = question::ask(&question, &mut input, &mut output, false)? else {
                    return Ok(());
                };
                SessionCommand::Answer(AnswerQuestion {
                    question_id: question.id,
                    answer,
                })
            }
            (_, SessionPhase::AnswerRecorded(_)) => SessionCommand::Resume,
            _ => {
                if let Some(status) = &status {
                    status.activity(TerminalState::Ready, None)?;
                }
                let line = match read_prompt(&mut input, &mut output, "> ", true)? {
                    PromptLine::Submitted(line) => line,
                    PromptLine::Interrupted => continue,
                    PromptLine::Eof => return Ok(()),
                };
                if line.trim() == "/exit" {
                    return Ok(());
                }
                if line.trim().is_empty() {
                    continue;
                }
                let command_line = line.trim_end_matches(['\r', '\n']).trim_start();
                let (command, argument) = command_line
                    .split_once(char::is_whitespace)
                    .unwrap_or((command_line, ""));
                if command == "/turn" {
                    turns.handle(argument, &session, turn_owner, &mut input, &mut output)?;
                    continue;
                }
                if command == "/queue" {
                    pending_input::manage(
                        argument,
                        pending,
                        &mut input,
                        &mut TerminalRenderer::new(&mut output),
                    )?;
                    continue;
                }
                if matches!(
                    command,
                    "/session" | "/sessions" | "/model" | "/profile" | "/new" | "/fork" | "/resume"
                ) && let Some(manager) = agents.sessions.as_mut()
                {
                    if matches!(command, "/model" | "/profile")
                        && !argument.trim().is_empty()
                        && turns.owns_question(instance, &session.phase())
                    {
                        TerminalRenderer::new(&mut output).render(TerminalEvent::Error(
                            "Answer the background question before replacing this session. See /turn list.",
                        ))?;
                        continue;
                    }
                    match sessions::handle(
                        command,
                        argument.trim(),
                        manager,
                        &mut input,
                        &mut output,
                    ) {
                        Ok(Some(view)) => {
                            if let Some(activity) = activity.take() {
                                activity.stop().await;
                            }
                            let changed = instance != view.session.snapshot().instance_id;
                            session = view.session;
                            instance = session.snapshot().instance_id;
                            let coordination = session.coordination();
                            team = team::TeamBoard::new(coordination.team());
                            background_agents = agent_commands::AgentCommands::new(coordination);
                            model = view.model;
                            if let Some(status) = &status {
                                status.background(Vec::new(), 0, &[])?;
                                status.context_usage(String::new())?;
                                status.session_goal(None)?;
                                activity = Some(activity::Activity::watch(
                                    &session,
                                    Some(manager),
                                    status.clone(),
                                    notices.clone(),
                                ));
                            }
                            if let (Some(memory), Some(selected)) =
                                (memory.as_deref_mut(), view.memory)
                            {
                                *memory = MemoryView(selected);
                            }
                            sessions::show(manager, command, argument, &mut output)?;
                            if interactive && changed && !matches!(command, "/model" | "/profile") {
                                trust::show(&session, Some(manager), &mut output)?;
                                recap::show(&session, &mut output, status.as_ref())?;
                            }
                        }
                        Ok(None) => {}
                        Err(error) => TerminalRenderer::new(&mut output)
                            .render(TerminalEvent::Error(&error.to_string()))?,
                    }
                    continue;
                }
                if command != "/help"
                    && turns.has_owner(instance)
                    && matches!(session.permission_policy(), Err(RuntimeError::Busy))
                {
                    TerminalRenderer::new(&mut output).render(TerminalEvent::Error(
                        "Session is busy. Use /turn list, /turn start <prompt>, /new or /resume <number>.",
                    ))?;
                    continue;
                }
                if turns.owns_question(instance, &session.phase()) && !command.starts_with('/') {
                    TerminalRenderer::new(&mut output).render(TerminalEvent::Error(
                        "A background turn needs an answer. Use /turn list to find the turn ID.",
                    ))?;
                    continue;
                }
                if command == "/trust" {
                    if let Err(error) = trust::handle(
                        argument.trim(),
                        &session,
                        workspace,
                        agents.sessions.as_mut(),
                        &mut input,
                        &mut output,
                    ) {
                        TerminalRenderer::new(&mut output)
                            .render(TerminalEvent::Error(&error.to_string()))?;
                    }
                    continue;
                }
                if command == "/mode" {
                    mode::handle(argument, &session, agents.sessions.as_mut(), &mut output)?;
                    trust::show(&session, agents.sessions.as_ref(), &mut output)?;
                    continue;
                }
                if command == "/agents" {
                    if argument.trim().is_empty() {
                        team.show_agents(&model, &mut output)?;
                    } else {
                        TerminalRenderer::new(&mut output)
                            .render(TerminalEvent::Error("Usage: /agents"))?;
                    }
                    continue;
                }
                if command == "/team" {
                    team.dispatch(argument, &mut output, |goal| {
                        session.create_team(
                            goal,
                            agents.home.map(ToOwned::to_owned),
                            agents.config.map(ToOwned::to_owned),
                            agents
                                .sessions
                                .as_ref()
                                .and_then(|sessions| sessions.profile())
                                .map(str::to_owned),
                        )?;
                        Ok(())
                    })?;
                    continue;
                }
                if command == "/agent" {
                    background_agents
                        .handle(
                            argument,
                            agentor_runtime::BootstrapOptions {
                                directory: workspace.root(),
                                home: agents.home,
                                config_path: agents.config,
                                profile: agents.sessions.as_ref().and_then(|s| s.profile()),
                                policy: session.permission_policy()?,
                            },
                            &mut output,
                        )
                        .await?;
                    continue;
                }
                if command == "/workflow-run" {
                    workflow_runs::handle(&session, argument, &mut output)?;
                    continue;
                }
                if background_prompt::handle_with_status(
                    command,
                    argument,
                    &session,
                    &mut output,
                    status.as_ref(),
                )
                .await?
                    || compaction_commands::handle(command, argument, &session, &mut output).await?
                    || task_commands::handle_across(
                        command,
                        argument,
                        &session,
                        &agents
                            .sessions
                            .as_ref()
                            .map_or_else(Vec::new, |sessions| sessions.background_sessions()),
                        &mut output,
                    )
                    .await?
                {
                    continue;
                }
                if command == "/compact-generate" {
                    compaction::generate(argument, &session, &mut output).await?;
                    continue;
                }
                if command == "/memory-edit" {
                    memory::edit_command(argument, memory.as_deref_mut(), &mut input, &mut output)?;
                    continue;
                }
                if command == "/memory-delete" {
                    memory::delete_command(
                        argument,
                        memory.as_deref_mut(),
                        &mut input,
                        &mut output,
                    )?;
                    continue;
                }
                if command == "/memory-consolidate" {
                    memory::consolidate_command(
                        argument,
                        memory.as_deref(),
                        &mut input,
                        &mut output,
                    )?;
                    continue;
                }
                if commands::handle(command_line, &session, memory.as_deref(), &mut output)? {
                    continue;
                }
                if command.strip_prefix('/').is_some_and(|name| {
                    !name.is_empty()
                        && name
                            .chars()
                            .all(|ch| ch.is_ascii_alphanumeric() || ch == '-')
                }) {
                    TerminalRenderer::new(&mut output).render(TerminalEvent::Error(&format!(
                        "Unknown command {command}. Use /help."
                    )))?;
                    continue;
                }
                let message = if interactive {
                    line.strip_suffix('\n').unwrap_or(&line)
                } else {
                    line.trim_end_matches(['\r', '\n'])
                };
                if interactive && turns.running(instance) {
                    pending.push(agentor_runtime::InputKind::Steer, message.to_owned())?;
                    continue;
                }
                SessionCommand::Send(message.to_owned())
            }
        };
        if announce_wait {
            TerminalRenderer::new(&mut output)
                .render(TerminalEvent::Result("Waiting for model (Ctrl+C to stop)…"))?;
        }
        let mut renderer = TerminalRenderer::new(&mut output);
        let signal = async {
            if interactive {
                tokio::signal::ctrl_c().await
            } else {
                std::future::pending().await
            }
        };
        let (outcome, interrupted) =
            match foreground_turn::drive(&session, command, &mut input, &mut renderer, signal)
                .await?
            {
                foreground_turn::Outcome::Finished {
                    result,
                    interrupted,
                } => (result, interrupted),
                foreground_turn::Outcome::Detached(receipt) => {
                    turns.detach(&session, turn_owner, receipt, &mut renderer)?;
                    continue;
                }
                foreground_turn::Outcome::Redirect(text) => {
                    redirect = Some(text);
                    if let Some(status) = &status {
                        status.finish_markdown()?;
                    }
                    continue;
                }
            };
        if let Some(status) = &status {
            status.finish_markdown()?;
        }
        announce_wait = interactive && status.is_none();
        if !matches!(
            outcome,
            Ok(CommandResult::Completed {
                finish_reason: FinishReason::Stop,
                ..
            } | CommandResult::WaitingForAnswer(_))
        ) && !pending.snapshot().1.is_empty()
        {
            pending.pause(true);
        }
        match outcome {
            Ok(CommandResult::Completed { finish_reason, .. }) => {
                if finish_reason != FinishReason::Stop {
                    writeln!(output, "Model stopped: {finish_reason:?}")?;
                }
            }
            Ok(CommandResult::WaitingForAnswer(_)) => announce_wait = false,
            Err(RuntimeError::Cancelled) if interrupted => {
                renderer.finish()?;
                renderer.render(TerminalEvent::Error("model request cancelled"))?;
            }
            Err(RuntimeError::Busy | RuntimeError::WaitingForAnswer)
                if turns.has_owner(instance) =>
            {
                renderer.render(TerminalEvent::Error(
                    "The session is occupied by a background turn. See /turn list.",
                ))?;
            }
            Err(error) if session.can_continue_after(&error) => {
                let message = match error {
                    RuntimeError::Cancelled => "model request cancelled".to_owned(),
                    _ => error.to_string(),
                };
                renderer.render(TerminalEvent::Error(&message))?;
            }
            Err(error) => return Err(error.into()),
        }
    }
}

fn confirm(
    input: &mut impl PromptInput,
    output: &mut impl Write,
    prompt: &str,
) -> io::Result<bool> {
    if let Some(status) = input.status() {
        status.activity(TerminalState::WaitingForApproval, None)?;
    }
    TerminalRenderer::new(&mut *output).render(TerminalEvent::Result(prompt))?;
    let prompt = if input.is_interactive() {
        "Confirm > "
    } else {
        ""
    };
    Ok(matches!(read_prompt(input, output, prompt, false)?,
        PromptLine::Submitted(answer) if matches!(answer.as_str(), "yes\n" | "yes\r\n")))
}

fn read_prompt(
    input: &mut impl PromptInput,
    output: &mut impl Write,
    prompt: &str,
    remember: bool,
) -> io::Result<PromptLine> {
    // The editor blocks on a terminal read, but runtime workers must keep making
    // progress (including when the executor has only one worker).
    if tokio::runtime::Handle::try_current()
        .is_ok_and(|handle| handle.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread)
    {
        tokio::task::block_in_place(|| input.read_prompt(output, prompt, remember))
    } else {
        input.read_prompt(output, prompt, remember)
    }
}

fn find_task(
    session: &SessionHandle,
    task_type: TaskType,
    number: &str,
) -> Result<Option<TaskKey>, RuntimeError> {
    let Ok(number) = number.strip_prefix('#').unwrap_or(number).parse::<usize>() else {
        return Ok(None);
    };
    session.task_key(task_type, number)
}
