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
mod catalog;
mod commands;
mod compaction;
mod compaction_commands;
mod completion;
mod context;
mod conversations;
mod default_model;
mod foreground_turn;
mod goal;
mod help;
mod memory;
mod mode;
mod next_model;
mod path_rules;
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
    pub(crate) trust_database: Option<&'a Path>,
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
            trust_database: None,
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
    let mut instance = session.instance_id();
    let mut attachments = std::collections::HashMap::<_, Vec<agentor_protocol::ImageRef>>::new();
    let media = agentor_runtime::media::MediaStore::new(workspace.root());
    let files = std::sync::Arc::new(if status.is_some() {
        agentor_runtime::file_mentions::catalog(workspace.root()).unwrap_or_default()
    } else {
        Vec::new()
    });
    let mut announce_wait = interactive && status.is_none();
    let mut redirect = None;
    let mut recent = Vec::new();
    let mut live: Option<foreground_turn::Live> = None;
    let mut parked = conversations::Conversations::default();
    let mut local = None;
    let mut changes = std::collections::HashMap::<i64, Vec<catalog::Change>>::new();
    let mut policies = std::collections::HashMap::new();
    let mut dismissed = None;
    let mut wake_enabled = std::collections::HashSet::new();
    let mut checked_recovery = std::collections::HashSet::new();
    loop {
        if let Some(manager) = agents.sessions.as_mut() {
            manager.update_models();
        }
        let number = agents.sessions.as_ref().map_or(0, |s| s.current().number);
        if let Some(status) = &status {
            let mode = match session.permission_policy() {
                Ok(mut policy) => {
                    // A conversation may have been busy when another one granted workspace trust.
                    if policy.workspace_trust() == agentor_runtime::WorkspaceTrust::Undecided
                        && let Some(manager) = agents.sessions.as_mut()
                        && manager.workspace_trusted()
                    {
                        match manager.trust_session() {
                            Ok(()) => policy = session.permission_policy()?,
                            Err(error) => TerminalRenderer::new(&mut output)
                                .render(TerminalEvent::Error(&error.to_string()))?,
                        }
                    }
                    policies.insert(instance.0, policy);
                    mode::name(policy.mode())
                }
                Err(RuntimeError::Busy) => policies
                    .get(&instance.0)
                    .map_or("busy", |p| mode::name(p.mode())),
                Err(error) => return Err(error.into()),
            };
            status.configure(&model, mode)?;
            if let Ok((window, report)) = session.context_status() {
                status.context_usage(context::status_label(window, report))?;
            }
        } else {
            notices.proposal(&session);
            for notice in notices.drain() {
                TerminalRenderer::new(&mut output).render(TerminalEvent::Result(&notice))?;
            }
        }
        let phase = session.phase();
        if interactive && matches!(phase, SessionPhase::Idle) && wake_enabled.insert(instance) {
            session.enable_wakeup()?;
        }
        if live.is_none()
            && phase == SessionPhase::Idle
            && !turns.running(instance)
            && checked_recovery.insert(instance)
        {
            match foreground_turn::Live::recover(&session) {
                Ok(recovered) => live = recovered,
                Err(error) => TerminalRenderer::new(&mut output).render(TerminalEvent::Error(
                    &format!("Could not resume interrupted turn: {error}"),
                ))?,
            }
        }
        let pending = session.pending_input();
        input.select_chat(agents.sessions.as_ref().map_or(0, |s| s.current().number));
        if let Some(status) = &status {
            pending.enable_deferred_questions();
            let (suggestions, label) = completion::provider(
                &session,
                agents.sessions.as_ref(),
                turns,
                &recent,
                files.clone(),
            );
            input.suggestions(suggestions);
            status.session_label(label)?;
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
        if local.is_none()
            && live.is_none()
            && matches!(phase, SessionPhase::Idle)
            && !turns.running(instance)
            && let Some(list) = changes.get_mut(&number)
            && !list.is_empty()
        {
            local = Some(list.remove(0).line());
        }
        let next = if live.is_some() || local.is_some() {
            None
        } else if let Some(text) = redirect.take() {
            Some(text)
        } else if matches!(phase, SessionPhase::Idle) && !turns.running(instance) {
            pending.take_next()?
        } else {
            None
        };
        let handoff = next
            .as_ref()
            .map(|message: &agentor_runtime::PendingMessage| message.id);
        let command = match (next, phase) {
            _ if live.is_some() && local.is_none() => None,
            (Some(message), _) => {
                if let Some(status) = &status {
                    status.restore_prompt(&pending_input::display_text(&message.text))?;
                }
                Some(SessionCommand::Send(message.text))
            }
            (_, SessionPhase::WaitingForAnswer(question))
                if !detached_question
                    && local.is_none()
                    && dismissed != Some((instance, question.id)) =>
            {
                if let Some(status) = &status {
                    status.activity(TerminalState::WaitingForAnswer, None)?;
                }
                let Some(answer) =
                    question::ask(&question, &mut input, &mut output, status.is_some())?
                else {
                    if status.is_some() {
                        dismissed = Some((instance, question.id));
                        TerminalRenderer::new(&mut output).render(TerminalEvent::Result(
                            "Question pending · /question to reply",
                        ))?;
                        continue;
                    }
                    return Ok(());
                };
                Some(SessionCommand::Answer(AnswerQuestion {
                    question_id: question.id,
                    answer,
                }))
            }
            (_, phase) => {
                let recorded = matches!(phase, SessionPhase::AnswerRecorded(_));
                // The keyboard belongs to the editor before the status says so:
                // what is typed on "Ready" must not reach the terminal's own
                // line editing, which echoes it and loses the Enter.
                let mut keyboard = None;
                if live.is_none()
                    && let Some(status) = &status
                {
                    keyboard = Some(agentor_tui::RawInput::open()?);
                    status.activity(TerminalState::Ready, None)?;
                }
                let line = if let Some(line) = local.take() {
                    line
                } else {
                    let count = attachments.get(&instance).map_or(0, Vec::len);
                    let prompt = if recorded && count == 0 {
                        "Answer saved · /continue or new message > ".to_owned()
                    } else if count == 0 {
                        "> ".to_owned()
                    } else {
                        format!("[{count} images] > ")
                    };
                    let prompt = match next_model::accepted(&session) {
                        Some(to) => format!("{to} · next message {prompt}"),
                        None => prompt,
                    };
                    let line = if interactive
                        && (turns.running(instance)
                            || (matches!(phase, SessionPhase::Idle)
                                && session.pending_wakeup().is_some()))
                    {
                        let Some(line) =
                            read_or_wakeup(&session, turns, &mut input, &mut output, &prompt)
                                .await?
                        else {
                            if session.pending_wakeup().is_none() {
                                continue;
                            }
                            match foreground_turn::Live::start_wakeup(&session) {
                                Ok(active) => live = Some(active),
                                Err(error) => {
                                    session.cancel_wakeup();
                                    TerminalRenderer::new(&mut output)
                                        .render(TerminalEvent::Error(&error.to_string()))?;
                                }
                            }
                            continue;
                        };
                        line
                    } else {
                        read_prompt(&mut input, &mut output, &prompt, true)?
                    };
                    match line {
                        PromptLine::Submitted(line) => line,
                        PromptLine::Interrupted => continue,
                        PromptLine::Eof => return Ok(()),
                    }
                };
                drop(keyboard);
                if line.trim() == "/exit" {
                    if let Some(active) = live.take() {
                        active.receipt.cancel();
                        let _ = active.receipt.wait().await;
                    }
                    return Ok(());
                }
                if line.trim().is_empty() {
                    continue;
                }
                let command_line = line.trim_end_matches(['\r', '\n']).trim_start();
                // Keep trust in the terminal path below: it supports reading cached
                // status during a turn and requires a separate interactive confirmation.
                let command_name = command_line.split_whitespace().next();
                if command_name != Some(agentor_protocol::CommandName::Trust.name())
                    && let Some(command) = agentor_protocol::OperatorCommand::parse(command_line)
                {
                    let mut renderer = TerminalRenderer::new(&mut output);
                    match command {
                        Ok(command) => {
                            let message =
                                wait_or_interrupt(agentor_runtime::operator_commands::execute(
                                    command,
                                    &session,
                                    agents.sessions.as_mut(),
                                ))
                                .await?;
                            match message {
                                Some(Ok(message)) => {
                                    renderer.render(TerminalEvent::Result(&message))?
                                }
                                Some(Err(error)) => {
                                    renderer.render(TerminalEvent::Error(&error.to_string()))?
                                }
                                None => {
                                    renderer.render(TerminalEvent::Result("Command cancelled."))?
                                }
                            }
                        }
                        Err(error) => renderer.render(TerminalEvent::Error(error))?,
                    }
                    continue;
                }
                let (command, argument) = command_line
                    .split_once(char::is_whitespace)
                    .unwrap_or((command_line, ""));
                let command = if command == "/models" {
                    "/model"
                } else {
                    command
                };
                if let Some(spec) = catalog::COMMANDS.iter().find(|spec| spec.name == command) {
                    recent.retain(|name| *name != command);
                    recent.insert(0, spec.name);
                    recent.truncate(4);
                    if live.is_some() || turns.running(instance) {
                        let mut renderer = TerminalRenderer::new(&mut output);
                        match spec.during_turn(argument.trim()) {
                            catalog::Availability::Choose if live.is_some() => {
                                let change = match catalog::Change::parse(
                                    command,
                                    argument.trim(),
                                    agents.sessions.as_ref(),
                                ) {
                                    Ok(change) => change,
                                    Err(error) => {
                                        renderer.render(TerminalEvent::Error(&error))?;
                                        continue;
                                    }
                                };
                                renderer.render(TerminalEvent::Result(&format!(
                                    "When should I apply {}?",
                                    change.line()
                                )))?;
                                match choose(
                                    &mut input,
                                    renderer.output_mut(),
                                    "Apply > ",
                                    vec![
                                        "After the current task".into(),
                                        "Stop the task and apply now".into(),
                                        "Cancel".into(),
                                    ],
                                )? {
                                    Some(0) => {
                                        let list = changes.entry(number).or_default();
                                        list.retain(|c| {
                                            std::mem::discriminant(c)
                                                != std::mem::discriminant(&change)
                                        });
                                        list.push(change);
                                        renderer.render(TerminalEvent::Result(
                                            "Scheduled before the next task.",
                                        ))?;
                                    }
                                    Some(1) => {
                                        if let Some(active) = &mut live {
                                            active.interrupt(None);
                                        }
                                        changes.insert(number, vec![change]);
                                    }
                                    _ => (),
                                }
                                continue;
                            }
                            catalog::Availability::Now => (),
                            _ => {
                                renderer.render(TerminalEvent::Result(
                                    "Available after this task. Use /cancel to stop it.",
                                ))?;
                                continue;
                            }
                        }
                        if matches!(command, "/mode" | "/trust")
                            && let Some(policy) = policies.get(&instance.0)
                        {
                            trust::show_policy(
                                *policy,
                                agents.sessions.as_ref(),
                                renderer.output_mut(),
                            )?;
                            continue;
                        }
                        if command == "/context" {
                            let report = *session.subscribe_context().borrow();
                            context::show(report.as_ref(), renderer.output_mut())?;
                            context::team(session.runtime_usage(), renderer.output_mut())?;
                            continue;
                        }
                    }
                }
                if command == "/cancel" || command == "/now" {
                    if command == "/now" && argument.trim().is_empty()
                        || command == "/cancel" && !argument.trim().is_empty()
                    {
                        TerminalRenderer::new(&mut output)
                            .render(TerminalEvent::Error("Usage: /cancel or /now <message>"))?;
                        continue;
                    }
                    if let Some(active) = &mut live {
                        let replacement = if command == "/now" {
                            match pending.redirect(argument.trim().to_owned()) {
                                Ok(item) => Some(item),
                                Err(error) => {
                                    input.restore_draft(command_line.to_owned());
                                    TerminalRenderer::new(&mut output)
                                        .render(TerminalEvent::Error(&error.to_string()))?;
                                    continue;
                                }
                            }
                        } else {
                            None
                        };
                        active.interrupt(replacement);
                    } else if command == "/now" {
                        if turns.running(instance)
                            || matches!(session.phase(), SessionPhase::WaitingForAnswer(_))
                        {
                            input.restore_draft(command_line.to_owned());
                            TerminalRenderer::new(&mut output).render(TerminalEvent::Error(
                                "Resolve the pending question or stop the background task first.",
                            ))?;
                        } else {
                            match pending.redirect(argument.trim().to_owned()) {
                                Ok(item) => redirect = Some(item),
                                Err(error) => {
                                    input.restore_draft(command_line.to_owned());
                                    TerminalRenderer::new(&mut output)
                                        .render(TerminalEvent::Error(&error.to_string()))?;
                                }
                            }
                        }
                    } else if !turns.cancel_current(instance) {
                        TerminalRenderer::new(&mut output)
                            .render(TerminalEvent::Result("No active task."))?;
                    }
                    continue;
                }
                if command == "/next-model" {
                    let dialogue = agents.sessions.as_ref().map_or_else(
                        || "this conversation".into(),
                        |sessions| {
                            let entry = sessions.current();
                            format!("#{} {}", entry.number, entry.title)
                        },
                    );
                    next_model::handle(argument, &dialogue, &session, &mut input, &mut output)?;
                    continue;
                }
                if command == "/default-model" {
                    default_model::handle(argument, &session, &mut input, &mut output)?;
                    notices.proposal(&session);
                    continue;
                }
                if command == "/next" {
                    if argument.trim().is_empty() {
                        input.restore_draft("/next ".into());
                    } else if (live.is_some() || turns.running(instance))
                        && let Some(reason) = next_model::hold(&session)
                    {
                        input.restore_draft(command_line.to_owned());
                        TerminalRenderer::new(&mut output).render(TerminalEvent::Error(&reason))?;
                    } else {
                        pending_input::enqueue(
                            pending,
                            agentor_runtime::InputKind::Next,
                            argument.trim().into(),
                            &mut input,
                            &mut TerminalRenderer::new(&mut output),
                        )?;
                    }
                    continue;
                }
                if command == "/turn" {
                    turns.handle(argument, &session, turn_owner, &mut input, &mut output)?;
                    continue;
                }
                if command == "/question" {
                    let others = agents
                        .sessions
                        .as_ref()
                        .map_or_else(Vec::new, |s| s.background_sessions());
                    if let Some(reply) =
                        question::open(argument, &session, others, turns, &mut input, &mut output)?
                    {
                        let target = reply.owner.instance_id();
                        // The phase can reach WaitingForAnswer just before the observer sees completion.
                        let previous = if target == instance {
                            live.take()
                        } else {
                            parked.resume(target).await?
                        };
                        if let Some(active) = previous
                            && let Err(error) = active.receipt.wait().await
                        {
                            TerminalRenderer::new(&mut output)
                                .render(TerminalEvent::Error(&error.to_string()))?;
                            continue;
                        }
                        match foreground_turn::Live::start(
                            &reply.owner,
                            SessionCommand::Answer(reply.answer),
                        ) {
                            Ok(active) if target == instance => {
                                live = Some(active);
                                dismissed = None;
                            }
                            Ok(active) => parked.park(
                                reply.owner,
                                reply.number,
                                active,
                                notices.clone(),
                                changes
                                    .get(&reply.number)
                                    .is_some_and(|list| !list.is_empty()),
                            ),
                            Err(error) => TerminalRenderer::new(&mut output)
                                .render(TerminalEvent::Error(&error.to_string()))?,
                        }
                    }
                    continue;
                }
                if matches!(command, "/connect" | "/disconnect" | "/providers") {
                    let result =
                        crate::providers::slash(command, argument.trim(), &mut input, &mut output)
                            .await
                            .and_then(|connected| {
                                if command != "/providers"
                                    && agents.config.is_none()
                                    && let Some(manager) = agents.sessions.as_mut()
                                {
                                    manager.reload_connections()?;
                                    if connected.is_some() && interactive {
                                        local = Some("/models".into());
                                    }
                                }
                                Ok(())
                            });
                    if let Err(error) = result {
                        TerminalRenderer::new(&mut output)
                            .render(TerminalEvent::Error(&error.to_string()))?;
                    }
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
                if interactive
                    && command_line.trim() == "/models"
                    && live.is_none()
                    && !turns.running(instance)
                    && let Some(manager) = agents.sessions.as_ref()
                {
                    let items: Vec<_> = manager.models().map(str::to_owned).collect();
                    if !items.is_empty() {
                        if let Some(i) = choose(&mut input, &mut output, "Model > ", items.clone())?
                        {
                            local = Some(format!("/model {}", items[i]));
                        }
                        continue;
                    }
                }
                let changes_settings = matches!(command, "/model" | "/profile" | "/effort");
                if command == "/effort" && agents.sessions.is_none() {
                    TerminalRenderer::new(&mut output).render(TerminalEvent::Error(
                        "Reasoning effort requires a configured session.",
                    ))?;
                    continue;
                }
                if (changes_settings
                    || matches!(
                        command,
                        "/session" | "/sessions" | "/new" | "/fork" | "/resume"
                    ))
                    && let Some(manager) = agents.sessions.as_mut()
                {
                    if changes_settings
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
                    )
                    .await
                    {
                        Ok(Some(view)) => {
                            if let Some(activity) = activity.take() {
                                activity.stop().await;
                            }
                            let changed = instance != view.session.instance_id();
                            if changed {
                                if let Some(status) = &status {
                                    status.finish_markdown()?;
                                }
                                if let Some(active) = live.take() {
                                    parked.park(
                                        session.clone(),
                                        number,
                                        active,
                                        notices.clone(),
                                        changes.get(&number).is_some_and(|list| !list.is_empty()),
                                    );
                                }
                                live = parked.resume(view.session.instance_id()).await?;
                            }
                            session = view.session;
                            instance = session.instance_id();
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
                            if interactive && changed && !changes_settings {
                                if live.is_none() {
                                    trust::show(&session, Some(manager), &mut output)?;
                                }
                                recap::show(&session, &mut output, status.as_ref())?;
                            }
                        }
                        Ok(None) => {}
                        Err(error) => TerminalRenderer::new(&mut output)
                            .render(TerminalEvent::Error(&error.to_string()))?,
                    }
                    continue;
                }
                if matches!(session.phase(), SessionPhase::WaitingForAnswer(_))
                    && !command.starts_with('/')
                {
                    input.restore_draft(command_line.to_owned());
                    TerminalRenderer::new(&mut output).render(TerminalEvent::Error(
                        "A question is waiting. Use /question to reply.",
                    ))?;
                    continue;
                }
                if command == "/mcp" {
                    let result = wait_or_interrupt(session.manage_mcp(argument)).await?;
                    let mut renderer = TerminalRenderer::new(&mut output);
                    match result {
                        None => {
                            renderer.render(TerminalEvent::Result("MCP operation cancelled."))?
                        }
                        Some(Err(e)) => renderer.render(TerminalEvent::Error(&e.to_string()))?,
                        Some(Ok(data)) => {
                            for item in data.as_array().into_iter().flatten() {
                                let server = item["server"].as_str().unwrap_or_default();
                                let line = if let Some(tool) = item["tool"].as_str() {
                                    format!(
                                        "{server}.{tool}  {}",
                                        item["description"].as_str().unwrap_or_default()
                                    )
                                } else {
                                    let mut line = format!(
                                        "{server}  {}  {}",
                                        item["state"].as_str().unwrap_or_default(),
                                        item["auth"].as_str().unwrap_or_default()
                                    );
                                    for key in ["error", "denied", "events"] {
                                        if !item[key].is_null()
                                            && item[key] != serde_json::json!([])
                                            && item[key] != serde_json::json!({})
                                        {
                                            line.push_str(&format!("  {key}: {}", item[key]));
                                        }
                                    }
                                    line
                                };
                                renderer.render(TerminalEvent::Result(&line))?;
                            }
                        }
                    }
                    continue;
                }
                if command == "/permissions" {
                    if let Err(error) =
                        path_rules::handle(argument, workspace.root(), &mut input, &mut output)
                    {
                        TerminalRenderer::new(&mut output)
                            .render(TerminalEvent::Error(&error.to_string()))?;
                    }
                    continue;
                }
                if command == "/trust" {
                    if let Err(error) = trust::handle(
                        argument.trim(),
                        &session,
                        workspace,
                        agents.trust_database,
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
                if matches!(command, "/attach" | "/paste" | "/images" | "/detach") {
                    let images = attachments.entry(instance).or_default();
                    let result = edit_images(&media, images, command, argument.trim());
                    let mut renderer = TerminalRenderer::new(&mut output);
                    match result {
                        Ok(summary) => renderer.render(TerminalEvent::Result(&summary))?,
                        Err(error) => renderer.render(TerminalEvent::Error(&error.to_string()))?,
                    }
                    continue;
                }
                if commands::handle(command_line, &session, memory.as_deref(), &mut output)? {
                    continue;
                }
                if let Some(request) = agentor_runtime::parse_skill_command(command_line) {
                    let request = match request {
                        Ok(request) if !turns.running(instance) => request,
                        other => {
                            let message = other.err().map_or_else(
                                || "Wait for the current turn before activating a skill.".into(),
                                |error| error.to_string(),
                            );
                            TerminalRenderer::new(&mut output)
                                .render(TerminalEvent::Error(&message))?;
                            continue;
                        }
                    };
                    Some(request)
                } else {
                    let resume = recorded && command_line.trim() == "/continue";
                    if !resume && catalog::is_command(command_line) {
                        if interactive {
                            input.restore_draft(command_line.to_owned());
                        }
                        TerminalRenderer::new(&mut output).render(TerminalEvent::Error(
                            &format!("Unknown command {command}. Use /help."),
                        ))?;
                        continue;
                    }
                    let message = if interactive {
                        line.strip_suffix('\n').unwrap_or(&line)
                    } else {
                        line.trim_end_matches(['\r', '\n'])
                    };
                    if interactive && (live.is_some() || turns.running(instance)) {
                        if let Some(reason) = next_model::hold(&session) {
                            input.restore_draft(message.to_owned());
                            TerminalRenderer::new(&mut output)
                                .render(TerminalEvent::Error(&reason))?;
                            continue;
                        }
                        let request = match agentor_runtime::file_mentions::terminal_command(
                            workspace.root(),
                            &media,
                            message,
                            Vec::new(),
                        ) {
                            Ok(request) => request,
                            Err(error) => {
                                input.restore_draft(message.to_owned());
                                TerminalRenderer::new(&mut output)
                                    .render(TerminalEvent::Error(&error.to_string()))?;
                                continue;
                            }
                        };
                        let (text, images) = match request {
                            SessionCommand::Send(text) => (text, Vec::new()),
                            SessionCommand::SendImages { text, images } => (text, images),
                            _ => unreachable!(),
                        };
                        pending.push_with_images(
                            agentor_runtime::InputKind::Steer,
                            text,
                            images,
                        )?;
                        continue;
                    }
                    if resume {
                        Some(SessionCommand::Resume)
                    } else {
                        let images = attachments.get(&instance).cloned().unwrap_or_default();
                        match agentor_runtime::file_mentions::terminal_command(
                            workspace.root(),
                            &media,
                            message,
                            images,
                        ) {
                            Ok(request) => {
                                attachments.remove(&instance);
                                Some(request)
                            }
                            Err(error) => {
                                input.restore_draft(message.to_owned());
                                TerminalRenderer::new(&mut output)
                                    .render(TerminalEvent::Error(&error.to_string()))?;
                                continue;
                            }
                        }
                    }
                }
            }
        };
        if announce_wait && command.is_some() {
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
        // A message the chosen model refuses is not sent: it returns to the prompt.
        let unsent = command
            .clone()
            .filter(|_| next_model::accepted(&session).is_some());
        let started = command
            .map(|command| match handoff {
                Some(id) => foreground_turn::Live::start_pending(&session, id),
                None => foreground_turn::Live::start(&session, command),
            })
            .transpose();
        let result = match started {
            Err(error) => foreground_turn::Outcome::Finished {
                result: Err(error),
                interrupted: false,
            },
            Ok(started) => {
                if started.is_some() {
                    live = started;
                }
                foreground_turn::drive(&session, &mut live, &mut input, &mut renderer, signal)
                    .await?
            }
        };
        let (outcome, interrupted) = match result {
            foreground_turn::Outcome::Command(line) => {
                local = Some(line);
                continue;
            }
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
            Err(error) if error.is_assignment_paused() && session.can_continue_after(&error) => {
                renderer.render(TerminalEvent::Result(
                    "Task paused · Send a message to continue.",
                ))?;
            }
            Err(error) if session.can_continue_after(&error) => {
                let message = match error {
                    RuntimeError::Cancelled => "model request cancelled".to_owned(),
                    _ => error.to_string(),
                };
                renderer.render(TerminalEvent::Error(&message))?;
                if matches!(error, RuntimeError::NextModel(_)) {
                    match unsent {
                        Some(SessionCommand::Send(text)) => input.restore_draft(text),
                        Some(SessionCommand::SendImages { text, images }) => {
                            input.restore_draft(text);
                            attachments.insert(instance, images);
                        }
                        _ => {}
                    }
                }
            }
            Err(error) => return Err(error.into()),
        }
    }
}

pub(crate) fn choose(
    input: &mut impl PromptInput,
    output: &mut impl Write,
    prompt: &str,
    options: Vec<String>,
) -> io::Result<Option<usize>> {
    let count = options.len();
    if input.status().is_some() {
        input.answer_choices(options);
    } else {
        for (i, label) in options.iter().enumerate() {
            writeln!(output, "{}. {label}", i + 1)?;
        }
    }
    let PromptLine::Submitted(line) = read_prompt(input, output, prompt, false)? else {
        return Ok(None);
    };
    Ok(line
        .trim()
        .parse::<usize>()
        .ok()
        .and_then(|i| i.checked_sub(1))
        .filter(|&i| i < count))
}

fn confirm(
    input: &mut impl PromptInput,
    output: &mut impl Write,
    prompt: &str,
) -> io::Result<bool> {
    if let Some(status) = input.status() {
        status.activity(TerminalState::WaitingForApproval, None)?;
        status.approval_panel("Approval required", &[prompt])?;
    } else {
        TerminalRenderer::new(&mut *output).render(TerminalEvent::Result(prompt))?;
    }
    read_confirmation(input, output)
}

fn read_confirmation(input: &mut impl PromptInput, output: &mut impl Write) -> io::Result<bool> {
    let prompt = if input.is_interactive() {
        "Confirm > "
    } else {
        ""
    };
    Ok(matches!(read_prompt(input, output, prompt, false)?,
        PromptLine::Submitted(answer) if matches!(answer.as_str(), "yes\n" | "yes\r\n")))
}

fn edit_images(
    store: &agentor_runtime::media::MediaStore,
    images: &mut Vec<agentor_protocol::ImageRef>,
    command: &str,
    arg: &str,
) -> io::Result<String> {
    match command {
        "/attach" if !arg.is_empty() => {
            images.push(store.import(std::path::Path::new(arg.trim_matches(['\'', '"'])))?)
        }
        "/paste" if arg.is_empty() => {
            let (width, height, bytes) = agentor_tui::clipboard_image()?;
            images.push(store.rgba(width, height, bytes)?);
        }
        "/detach" if arg == "all" => images.clear(),
        "/detach" => {
            let n = if arg.is_empty() {
                images.len()
            } else {
                arg.parse().unwrap_or(0)
            };
            if !(1..=images.len()).contains(&n) {
                return Err(io::Error::other("Choose an image number from /images"));
            }
            images.remove(n - 1);
        }
        "/images" if arg.is_empty() => {}
        _ => {
            return Err(io::Error::other(
                "Use /attach PATH, /paste, /images or /detach [NUMBER|all]",
            ));
        }
    }
    if images.is_empty() {
        return Ok("No images attached".into());
    }
    Ok(images
        .iter()
        .enumerate()
        .map(|(i, v)| {
            format!(
                "#{} {} {}×{} · {}",
                i + 1,
                v.mime,
                v.width,
                v.height,
                &v.digest[..8]
            )
        })
        .collect::<Vec<_>>()
        .join("\n"))
}

/// A detached turn may arm a wake while the chat editor is already open.
/// Poll once more on completion so buffered submissions (including /stop wake)
/// win the race, without discarding a partially typed draft.
async fn read_or_wakeup(
    session: &SessionHandle,
    turns: &background_turn::BackgroundTurns,
    input: &mut impl PromptInput,
    output: &mut impl Write,
    prompt: &str,
) -> io::Result<Option<PromptLine>> {
    let _raw = input
        .status()
        .is_some()
        .then(agentor_tui::RawInput::open)
        .transpose()?;
    let instance = session.instance_id();
    while turns.running(instance) {
        if let Some(line) = input.poll_chat_prompt(output, prompt)? {
            return Ok(Some(line));
        }
        tokio::time::sleep(std::time::Duration::from_millis(33)).await;
    }
    if !matches!(session.phase(), SessionPhase::Idle) || session.pending_wakeup().is_none() {
        // Re-evaluate the session phase after a detached turn finishes.
        return Ok(Some(PromptLine::Interrupted));
    }
    poll_until_wakeup(input, output, prompt, session.wait_wakeup()).await
}

async fn poll_until_wakeup(
    input: &mut impl PromptInput,
    output: &mut impl Write,
    prompt: &str,
    wake: impl Future<Output = ()>,
) -> io::Result<Option<PromptLine>> {
    tokio::pin!(wake);
    loop {
        if let Some(line) = input.poll_chat_prompt(output, prompt)? {
            return Ok(Some(line));
        }
        tokio::select! {
            _ = tokio::time::sleep(std::time::Duration::from_millis(33)) => (),
            _ = &mut wake => return input.poll_chat_prompt(output, prompt),
        }
    }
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
