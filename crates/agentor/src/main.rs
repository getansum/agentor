//! Точка входа Agentor.

mod cli;
mod console;
mod diagnostics;
mod headless;
mod mcp;
mod profiles_check;
mod providers;
mod snapshot_preview;
mod startup_sessions;
mod workflow_check;
mod workflow_order;
mod workflow_profiles;
mod workflow_step_run;

use std::{
    env,
    error::Error,
    io,
    path::{Path, PathBuf},
    process::ExitCode,
};

use agentor_diagnostics::Instrument;
use agentor_runtime::git_summary;
use agentor_runtime::{BootstrapOptions, saved_sessions::SavedSessions};
use agentor_runtime::{
    CancellationToken, DeletionPolicy, PermissionPolicy, SessionId, Workspace, WorkspaceTrust,
    application::{self, ConfiguredSession, SessionServices},
    hooks_check,
};
#[cfg(test)]
use agentor_runtime::{test_support as journal, test_support as tools};
use agentor_tui::{TerminalEvent, TerminalInput, TerminalRenderer};

use cli::{Command, GitTrust, SnapshotAction};

#[tokio::main]
async fn main() -> ExitCode {
    let argv = env::args_os().skip(1).collect::<Vec<_>>();
    let (mode, args) = match diagnostics::options(&argv) {
        Ok(options) => options,
        Err(error) => {
            eprintln!("--diagnostics: {error}");
            return ExitCode::FAILURE;
        }
    };
    if let [group, rest @ ..] = args
        && group == "diagnostics"
    {
        return match diagnostics::command(rest) {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) => {
                eprintln!("{error}");
                ExitCode::FAILURE
            }
        };
    }
    let command = cli::parse(args.iter().cloned());
    let _guard = match &command {
        Ok(Command::Help | Command::RenderedHelp(_)) => None,
        _ => match diagnostics::choose(mode, matches!(command, Ok(Command::Interactive { .. }))) {
            Ok(mode) => diagnostics::start(mode),
            Err(error) => {
                eprintln!("Diagnostics disabled: {error}");
                None
            }
        },
    };
    async {
        let started = std::time::Instant::now();
        agentor_diagnostics::info!(event = "run_started");
        let code = run(command, args).await;
        let elapsed_ms = started.elapsed().as_millis() as u64;
        match code {
            Ok(code) => {
                agentor_diagnostics::info!(event = "run_finished", exit_status = ?code, elapsed_ms);
                code
            }
            Err(error) => {
                agentor_diagnostics::error!(event = "run_failed", elapsed_ms);
                eprintln!("{error}");
                ExitCode::FAILURE
            }
        }
    }
    .instrument(agentor_diagnostics::info_span!("run"))
    .await
}

async fn run(
    command: io::Result<Command>,
    args: &[std::ffi::OsString],
) -> Result<ExitCode, Box<dyn Error>> {
    let command = command
        .inspect_err(|_| agentor_diagnostics::warn!(event = "command_parse_failed"))
        .map_err(|error| cli::parse_diagnostic(args, error))?;
    let global_providers = match &command {
        Command::Providers(_)
        | Command::Interactive { config: None, .. }
        | Command::Headless { config: None, .. }
        | Command::SessionResume { config: None, .. } => true,
        Command::GitIsolatedRun(options) => options.config.is_none(),
        _ => false,
    };
    if global_providers && agentor_runtime::auth::secure_inline_keys().await.is_err() {
        eprintln!(
            "Could not save provider keys. Check profile and global config permissions. Agentor will retry automatically."
        );
    }
    match command {
        Command::Help => {
            if args.len() > 1 {
                println!("{}", cli::legacy_help(args));
            } else {
                println!("{}", cli::SHORT_HELP);
            }
            Ok(ExitCode::SUCCESS)
        }
        Command::RenderedHelp(help) => {
            print!("{help}");
            Ok(ExitCode::SUCCESS)
        }
        Command::ProjectSessions { json } => {
            startup_sessions::list(&env::current_dir()?, json)?;
            Ok(ExitCode::SUCCESS)
        }
        Command::PromptLicenses => {
            println!("{}", agentor_runtime::PROMPT_LICENSES);
            Ok(ExitCode::SUCCESS)
        }
        Command::PromptInspect {
            config,
            agent,
            show_text,
        } => {
            let directory = env::current_dir()?;
            let home = user_home();
            let prompt = agentor_runtime::inspect_prompt(BootstrapOptions {
                directory: &directory,
                home: home.as_deref(),
                config_path: config.as_deref(),
                profile: agent.as_deref(),
                policy: agentor_runtime::read_only_policy(),
                environment: None,
            })?;
            if show_text {
                let mut renderer = TerminalRenderer::new(io::stdout().lock());
                renderer.render(TerminalEvent::TextDelta(prompt.system_text()))?;
                renderer.finish()?;
            } else {
                serde_json::to_writer(io::stdout().lock(), &prompt)?;
                println!();
            }
            Ok(ExitCode::SUCCESS)
        }
        Command::WorkflowCheck { path } => {
            println!("{}", workflow_check::check(&path)?);
            Ok(ExitCode::SUCCESS)
        }
        Command::WorkflowOrder { path } => {
            println!("{}", workflow_order::inspect(&path)?);
            Ok(ExitCode::SUCCESS)
        }
        Command::WorkflowSnapshotCheck { path } => {
            println!("{}", console::inspect_workflow_snapshot(&path)?);
            Ok(ExitCode::SUCCESS)
        }
        Command::WorkflowSnapshotReady { path } => {
            println!("{}", console::ready_workflow_snapshot(&path)?);
            Ok(ExitCode::SUCCESS)
        }
        Command::WorkflowSnapshotStep { path, id } => {
            println!("{}", console::workflow_snapshot_step_status(&path, &id)?);
            Ok(ExitCode::SUCCESS)
        }
        Command::WorkflowSnapshotInit { workflow, output } => {
            let workspace = snapshot_output_workspace(&output, "snapshot-init")?;
            let workflow = workflow_check::load_workflow(&workflow)?;
            console::initialize_workflow_snapshot(&workspace, &output, &workflow)?;
            Ok(ExitCode::SUCCESS)
        }
        Command::WorkflowStep { path, id } => {
            println!("{}", workflow_check::inspect_step(&path, &id)?);
            Ok(ExitCode::SUCCESS)
        }
        Command::WorkflowProfiles { workflow, config } => {
            println!("{}", workflow_profiles::validate(&workflow, &config)?);
            Ok(ExitCode::SUCCESS)
        }
        Command::WorkflowRunSnapshot {
            snapshot,
            config,
            output,
            checkpoints,
            read_only_tools,
            delegate,
            mcp,
            journal,
        } => {
            use agentor_runtime::workflow_control::{
                self, WorkflowGraphOptions, WorkflowRunJournal,
            };

            let workspace = snapshot_output_workspace(&output, "run-snapshot")?;
            let cancellation = CancellationToken::new();
            let run = workflow_control::run_graph_with_options(
                &snapshot,
                &config,
                &workspace,
                &output,
                WorkflowGraphOptions {
                    checkpoints,
                    read_only_tools,
                    delegate,
                    mcp: mcp
                        .as_ref()
                        .map(|(config, trust)| workflow_control::WorkflowMcp {
                            config,
                            trust_database: trust,
                        }),
                    journal: journal.as_ref().map(|journal| WorkflowRunJournal {
                        database: &journal.database,
                        session_id: &journal.id,
                    }),
                },
                &cancellation,
            );
            tokio::pin!(run);
            let summary = tokio::select! {
                biased;
                signal = tokio::signal::ctrl_c() => {
                    signal?;
                    cancellation.cancel();
                    run.await?
                }
                result = &mut run => result?,
            };
            println!(
                "Succeeded: {}\nFailed: {}\nBlocked: {}",
                summary.succeeded, summary.failed, summary.blocked
            );
            Ok(if summary.failed == 0 {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            })
        }
        Command::WorkflowRunStep { source, config, id } => {
            let cancellation = CancellationToken::new();
            let span = agentor_diagnostics::info_span!("workflow_step");
            let text = tokio::select! {
                biased;
                signal = tokio::signal::ctrl_c() => {
                    signal?;
                    return Err(workflow_step_run::WorkflowStepRunError::Cancelled.into());
                }
                result = workflow_step_run::run(source, &config, &id, &cancellation).instrument(span) => {
                    result.inspect_err(|_| agentor_diagnostics::warn!(event = "workflow_step_failed"))?
                },
            };
            let mut renderer = TerminalRenderer::new(io::stdout().lock());
            renderer.render(TerminalEvent::TextDelta(&text))?;
            renderer.finish()?;
            Ok(ExitCode::SUCCESS)
        }
        Command::Providers(action) => {
            providers::run(action).await?;
            Ok(ExitCode::SUCCESS)
        }
        Command::Mcp(action) => {
            mcp::run(action).await?;
            Ok(ExitCode::SUCCESS)
        }
        Command::ProfilesList { path } => {
            profiles_check::list(&path, &mut io::stdout().lock())?;
            Ok(ExitCode::SUCCESS)
        }
        Command::SessionActions(options) => {
            let id = SessionId::new(&options.id)?;
            let saved = SavedSessions::new(&env::current_dir()?, options.database)?;
            let actions = saved.external_actions(&id)?;
            serde_json::to_writer(io::stdout().lock(), &actions)?;
            println!();
            Ok(ExitCode::SUCCESS)
        }
        Command::SessionQuestion(options) => {
            let id = SessionId::new(&options.id)?;
            let question =
                SavedSessions::new(&env::current_dir()?, options.database)?.question(&id)?;
            let mut stdout = io::stdout().lock();
            serde_json::to_writer(&mut stdout, &question)?;
            io::Write::write_all(&mut stdout, b"\n")?;
            Ok(ExitCode::SUCCESS)
        }
        Command::SessionList { database } => {
            let sessions = SavedSessions::new(&env::current_dir()?, database)?.list()?;
            let ids = sessions.iter().map(SessionId::as_str).collect::<Vec<_>>();
            println!("{}", serde_json::to_string(&ids)?);
            Ok(ExitCode::SUCCESS)
        }
        Command::SessionQuality(options) => {
            let id = SessionId::new(&options.id)?;
            let report =
                SavedSessions::new(&env::current_dir()?, options.database)?.tool_quality(&id)?;
            println!("{}", serde_json::to_string(&report)?);
            Ok(ExitCode::SUCCESS)
        }
        Command::SessionStatus(options) => {
            let id = SessionId::new(&options.id)?;
            let status = SavedSessions::new(&env::current_dir()?, options.database)?.status(&id)?;
            println!("{}", serde_json::to_string(&status)?);
            Ok(ExitCode::SUCCESS)
        }
        Command::SessionAnswer {
            journal,
            question_id,
            answer,
        } => {
            let id = SessionId::new(&journal.id)?;
            SavedSessions::new(&env::current_dir()?, journal.database)?.answer_text(
                &id,
                question_id,
                &answer,
            )?;
            Ok(ExitCode::SUCCESS)
        }
        Command::HooksCheck { path } => {
            println!("{}", hooks_check::check(&path)?);
            Ok(ExitCode::SUCCESS)
        }
        Command::HooksPreview { config, event } => {
            println!("{}", hooks_check::preview(&config, &event)?);
            Ok(ExitCode::SUCCESS)
        }
        Command::WorkspaceTrustStatus { database } => {
            let status = match application::workspace_trust(&env::current_dir()?, &database)? {
                WorkspaceTrust::Trusted => "trusted",
                WorkspaceTrust::Untrusted => "untrusted",
                WorkspaceTrust::Undecided => "undecided",
            };
            println!("{}", serde_json::json!({ "status": status }));
            Ok(ExitCode::SUCCESS)
        }
        Command::WorkspaceTrustSet { database, decision } => {
            application::set_workspace_trust(&env::current_dir()?, &database, decision)?;
            Ok(ExitCode::SUCCESS)
        }
        Command::GitIsolatedRun(options) => run_isolated(*options).await,
        Command::GitWorktreePrepare {
            trust,
            commit_oid,
            destination,
            paths,
        } => {
            let directory = env::current_dir()?;
            let trust = git_trust(trust, &directory)?;
            let (path, count) = git_summary::prepare_worktree(
                &directory,
                trust,
                &commit_oid,
                &destination,
                &paths,
                |path| eprintln!("Already applied {:?}", path.as_str()),
            )?;
            println!("Created detached Git worktree at {path:?}\nApplied changes: {count}");
            Ok(ExitCode::SUCCESS)
        }
        Command::GitStartupCheck {
            trust,
            commit_oid,
            checkout,
            paths,
        } => {
            let directory = env::current_dir()?;
            let trust = git_trust(trust, &directory)?;
            let count =
                git_summary::check_startup(&directory, trust, &commit_oid, &checkout, &paths)?;
            println!("Transferable changes: {count}");
            Ok(ExitCode::SUCCESS)
        }
        Command::GitStartupApply {
            trust,
            commit_oid,
            checkout,
            paths,
        } => {
            let directory = env::current_dir()?;
            let trust = git_trust(trust, &directory)?;
            let count = git_summary::apply_startup(
                &directory,
                trust,
                &commit_oid,
                &checkout,
                &paths,
                |path| eprintln!("Already applied {:?}", path.as_str()),
            )?;
            println!("Applied changes: {count}");
            Ok(ExitCode::SUCCESS)
        }
        Command::SnapshotRecover { history, current } => {
            snapshot_preview::recover(&current, history)?;
            Ok(ExitCode::SUCCESS)
        }
        Command::Snapshot {
            action,
            mode,
            base,
            proposed,
            current,
            paths,
        } => {
            match action {
                SnapshotAction::Preview => println!(
                    "{}",
                    snapshot_preview::check(&base, &proposed, &current, paths, mode)?
                ),
                SnapshotAction::Apply { history } => {
                    apply_snapshot(&base, &proposed, &current, paths, mode, history)?;
                }
                SnapshotAction::Check => {
                    let count =
                        snapshot_preview::check_publication(&base, &proposed, &current, paths)?;
                    println!("Transferable changes: {count}");
                }
                SnapshotAction::StartupCheck => {
                    let count = snapshot_preview::check_startup_publication(
                        &base, &proposed, &current, paths,
                    )?;
                    println!("Transferable changes: {count}");
                }
            }
            Ok(ExitCode::SUCCESS)
        }
        Command::Interactive {
            selection,
            pick_session,
            config,
            agent,
            mode,
            trust_database,
            delegate,
            confirm_delete,
            mcp_config,
            lsp,
            embeddings,
            embeddings_database,
            journal,
            history,
            memory,
            write_hooks,
        } => {
            agentor_diagnostics::info!(event = "mode_selected", mode = "interactive");
            let directory = env::current_dir()?;
            let selection = if pick_session
                || (*selection == agentor_runtime::interactive::LaunchSession::Default
                    && journal.is_none())
            {
                let Some(selection) = startup_sessions::pick(&directory, !pick_session)? else {
                    return Ok(ExitCode::SUCCESS);
                };
                selection
            } else {
                *selection
            };
            let home = user_home();
            let environment = agentor_runtime::application::user_environment();
            let (policy, trust_database) = application::interactive_policy(
                &directory,
                home.as_deref(),
                journal.is_some(),
                trust_database,
                confirm_delete,
            )?;
            let trust = policy.workspace_trust();
            let (mut input, mut output) = TerminalInput::open();
            if config.is_none()
                && agentor_tui::PromptInput::is_interactive(&input)
                && agentor_runtime::auth::needs_setup()?
            {
                providers::connect(Default::default(), &mut input, &mut output).await?;
            }
            let (
                sessions,
                ConfiguredSession {
                    session,
                    workspace,
                    model,
                    memory,
                },
            ) = agentor_runtime::interactive::InteractiveSessions::launch_with_picker(
                BootstrapOptions {
                    directory: &directory,
                    home: home.as_deref(),
                    config_path: config.as_deref(),
                    profile: agent.as_deref(),
                    policy,
                    environment: None,
                },
                SessionServices {
                    journal,
                    history: history.map(|options| *options),
                    memory: memory.map(|m| *m),
                    write_hooks,
                    mcp_config,
                    lsp,
                    embeddings,
                    embeddings_database,
                    environment,
                },
                mode,
                delegate.unwrap_or(trust != WorkspaceTrust::Untrusted),
                selection,
                |keys| {
                    Ok(console::choose(
                        &mut input,
                        &mut output,
                        "Choose model > ",
                        keys.to_vec(),
                    )?)
                },
            )?;
            let mut memory = memory.map(console::MemoryView);
            Box::pin(console::run_configured_session(
                session,
                &workspace,
                &model,
                input,
                output,
                memory.as_mut(),
                console::AgentSettings {
                    trust_database: trust_database.as_deref(),
                    home: home.as_deref(),
                    config: config.as_deref(),
                    sessions: Some(sessions),
                },
            ))
            .await?;
            Ok(ExitCode::SUCCESS)
        }
        Command::Headless {
            images,
            config,
            agent,
            format,
            prompt,
            journal,
        } => {
            let session_id = match journal.as_ref() {
                Some(options) => SessionId::new(&options.id)?,
                None => headless::new_session_id()?,
            };
            agentor_diagnostics::info!(event = "mode_selected", mode = "headless");
            let mut output = headless::Output::new(format, session_id, io::stdout());
            let cancellation = CancellationToken::new();
            let command = headless::Command::SendImages {
                paths: images,
                prompt,
                database: journal.map(|j| j.database),
            };
            let outcome = await_headless_interrupt(
                &cancellation,
                Box::pin(headless::run(
                    config.as_deref(),
                    agent.as_deref(),
                    command,
                    &mut output,
                    &cancellation,
                )),
            )
            .await?;
            Ok(finish_headless(output, &outcome)?)
        }
        Command::SessionResume {
            config,
            agent,
            format,
            journal,
        } => {
            let id = SessionId::new(&journal.id)?;
            agentor_diagnostics::info!(event = "mode_selected", mode = "resume");
            let mut output = headless::Output::new(format, id, io::stdout());
            let cancellation = CancellationToken::new();
            let command = headless::Command::Resume {
                database: journal.database,
            };
            let outcome = await_headless_interrupt(
                &cancellation,
                Box::pin(headless::run(
                    config.as_deref(),
                    agent.as_deref(),
                    command,
                    &mut output,
                    &cancellation,
                )),
            )
            .await?;
            Ok(finish_headless(output, &outcome)?)
        }
    }
}

fn git_trust(trust: GitTrust, directory: &Path) -> Result<WorkspaceTrust, Box<dyn Error>> {
    let GitTrust::Stored(database) = trust else {
        return Ok(WorkspaceTrust::Trusted);
    };
    Ok(application::workspace_trust(directory, &database)?)
}

async fn await_headless_interrupt(
    cancellation: &CancellationToken,
    operation: impl Future<Output = io::Result<headless::Outcome>>,
) -> io::Result<headless::Outcome> {
    tokio::pin!(operation);
    tokio::select! {
        biased;
        signal = tokio::signal::ctrl_c() => {
            agentor_diagnostics::info!(event = "interrupt_requested");
            cancellation.cancel();
            signal?;
            operation.await
        }
        result = &mut operation => result,
    }
}

fn finish_headless(
    output: headless::Output<impl io::Write>,
    outcome: &headless::Outcome,
) -> io::Result<ExitCode> {
    match outcome {
        headless::Outcome::Completed { finish_reason, .. } => {
            agentor_diagnostics::info!(event = "headless_finished", status = "completed", reason = ?finish_reason)
        }
        headless::Outcome::NeedsInput { .. } => {
            agentor_diagnostics::info!(event = "headless_finished", status = "needs_input")
        }
        headless::Outcome::Failed { error, .. } => {
            agentor_diagnostics::error!(event = "headless_finished", status = "failed", reason = ?error)
        }
    }
    if let Some(diagnostic) = outcome.diagnostic() {
        eprintln!("{diagnostic}");
    }
    output.finish(outcome)?;
    Ok(headless::exit_code(outcome))
}

fn apply_snapshot(
    base: &Path,
    proposed: &Path,
    current: &Path,
    paths: Vec<agentor_runtime::SnapshotPath>,
    mode: snapshot_preview::SnapshotTransferMode,
    history: Option<cli::HistoryOptions>,
) -> Result<(), Box<dyn Error>> {
    let with_history = history.is_some();
    let result = snapshot_preview::apply_configured(base, proposed, current, paths, mode, history)
        .inspect_err(|error| {
            report_partial_snapshot(error);
            let needs_recovery = error.unknown_path().is_some()
                || matches!(error, snapshot_preview::SnapshotApplyWithHistoryError::History { .. });
            if with_history && needs_recovery {
                eprintln!("Run 'agentor snapshot recover --confirm' with the same history options and CURRENT directory. Do not replay the transfer.");
            }
        })?;
    if let Some(id) = result.recorded_change_set {
        println!("Recorded change set: {}", id.as_str());
    }
    if result.confirmed.is_empty() {
        println!("Snapshot transfer: no pending changes");
    }
    for path in result.confirmed {
        println!("Applied {:?}", path.as_str());
    }
    Ok(())
}

fn report_partial_snapshot(error: &snapshot_preview::SnapshotApplyWithHistoryError) {
    if let Some(id) = error.recorded_change_set() {
        println!("Recorded change set: {}", id.as_str());
    }
    for path in error.confirmed() {
        eprintln!("Already applied {:?}", path.as_str());
    }
    if let Some(stop) = error.publication_stop() {
        eprintln!("{stop}");
    }
}

async fn run_isolated(options: cli::IsolatedRunOptions) -> Result<ExitCode, Box<dyn Error>> {
    use agentor_runtime::isolated::{self, IsolatedOptions, IsolatedRun, IsolatedWorkItemRun};

    enum Run {
        Standalone(IsolatedRun),
        WorkItem(Box<IsolatedWorkItemRun>),
    }

    let directory = env::current_dir()?;
    let policy = |trust| {
        PermissionPolicy::new(
            agentor_runtime::PermissionMode::ReadWrite,
            DeletionPolicy::Deny,
            trust,
        )
    };
    let trust = git_trust(options.trust.clone(), &directory)?;
    let home = user_home();
    let cancellation = CancellationToken::new();
    let run_options = IsolatedOptions {
        source: BootstrapOptions {
            directory: &directory,
            home: home.as_deref(),
            config_path: options.config.as_deref(),
            profile: options.agent.as_deref(),
            policy: policy(trust),
            environment: None,
        },
        commit_oid: &options.commit_oid,
        checkout: &options.checkout,
        paths: &options.paths,
        // Лента координатора резолвится внутри run_work_item по номеру
        // сессии (n-й диалог каталога среды пользователя, новее выше).
        environment: None,
        session_id: SessionId::new("isolated")?,
        prompt: options.prompt,
        mode: options.mode,
    };
    // Номер сессии CLI резолвится внутри run_work_item: n-й диалог каталога
    // среды (новее выше). Чистый старт: старые номера журнала не читаются.
    let work_item = options
        .work_item
        .map(|item| agentor_runtime::isolated::WorkItemSelection {
            owner_session: item.owner_session,
            item: item.item,
        });
    let run = async {
        Ok::<_, Box<dyn Error>>(match work_item {
            Some(item) => Run::WorkItem(Box::new(
                isolated::run_work_item(run_options, item, &cancellation).await?,
            )),
            None => Run::Standalone(isolated::run_isolated(run_options, &cancellation).await?),
        })
    };
    tokio::pin!(run);
    let result = tokio::select! {
        biased;
        signal = tokio::signal::ctrl_c() => {
            signal?;
            cancellation.cancel();
            run.await?
        }
        result = &mut run => result?,
    };
    if cancellation.is_cancelled() {
        return Err(io::Error::new(
            io::ErrorKind::Interrupted,
            "isolated run cancelled before publication",
        )
        .into());
    }
    let paths = |paths: Vec<agentor_runtime::SnapshotPath>| {
        paths
            .iter()
            .map(|path| path.as_str().to_owned())
            .collect::<Vec<_>>()
    };
    let output = match result {
        Run::Standalone(result) => {
            let pending = result
                .transfer
                .paths()
                .map(|path| path.as_str().to_owned())
                .collect::<Vec<_>>();
            let published = options
                .publish
                .then(|| result.transfer.publish().map(paths))
                .transpose()?;
            serde_json::json!({"checkout": result.checkout.to_string_lossy(), "result": result.text, "pending": pending, "published": published})
        }
        Run::WorkItem(result) => {
            let pending = result
                .paths()
                .map(|path| path.as_str().to_owned())
                .collect::<Vec<_>>();
            let mut output = serde_json::json!({"checkout": result.checkout.to_string_lossy(), "result": result.text, "pending": pending, "published": null, "change_set": null});
            if options.publish {
                let checkout = result.checkout.clone();
                let trust = git_trust(options.trust, &directory)?;
                let publication = result
                    .publish_confirmed(policy(trust), &cancellation)
                    .inspect_err(|error| {
                        eprintln!("Retained worktree: {checkout:?}");
                        if let isolated::WorkItemRunError::Publication(error) = error {
                            report_partial_snapshot(error);
                        }
                    })?;
                output["published"] = serde_json::json!(paths(publication.confirmed));
                output["change_set"] = serde_json::json!(
                    publication
                        .recorded_change_set
                        .as_ref()
                        .map(|id| id.as_str())
                );
            }
            output
        }
    };
    println!("{output}");
    Ok(ExitCode::SUCCESS)
}

fn snapshot_output_workspace(path: &Path, command: &str) -> io::Result<Workspace> {
    if path.is_absolute() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{command} requires a workspace-relative path"),
        ));
    }
    Workspace::new(env::current_dir()?)
}

fn user_home() -> Option<PathBuf> {
    env::home_dir().filter(|path| path.is_absolute())
}
