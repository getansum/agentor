use std::{ffi::OsString, io, path::PathBuf};

use agentor_protocol::QuestionId;
use agentor_runtime::PermissionMode;
use agentor_runtime::SnapshotPath;
use agentor_runtime::application::{HistoryWorkspaceId, WorkspaceTrustDecision};
use agentor_runtime::hooks_check::{Event as HookEvent, ProjectPath};
use agentor_runtime::interactive::LaunchSession;
#[cfg(test)]
use agentor_runtime::memory::MemoryScope;

mod launch;
#[path = "cli/startup.rs"]
mod startup;
pub(crate) use startup::{SHORT_HELP, legacy_help, number as session_number, parse_diagnostic};

use crate::headless::Format;
use crate::snapshot_preview::SnapshotTransferMode;

pub(crate) const USAGE: &str =
    "    agentor run [--config PATH] [--agent NAME] [--format text|json|jsonl] [--session-db PATH --session ID] [--image PATH]... [--] PROMPT
        agentor run resume [--config PATH] [--agent NAME] --format json|jsonl --session-db PATH --session ID
       agentor session list --session-db PATH
       agentor session question --session-db PATH --session ID
       agentor session status --session-db PATH --session ID
       agentor session quality --session-db PATH --session ID
       agentor session actions --session-db PATH --session ID
       agentor session answer --session-db PATH --session ID --question ID -- ANSWER
        agentor workspace trust-status --trust-db PATH
        agentor workspace trust-set --trust-db PATH --confirm trusted|untrusted
       agentor profiles list PATH
       agentor prompt inspect [--config PATH] [--agent NAME] [--show-text]
       agentor workflow check PATH
       agentor workflow step PATH ID
       agentor workflow order PATH
       agentor workflow run-step --confirm WORKFLOW_PATH CONFIG_PATH ID
       agentor workflow run-snapshot-step --confirm SNAPSHOT_PATH CONFIG_PATH ID [--save-next OUTPUT_PATH]
       agentor workflow run-snapshot --confirm SNAPSHOT_PATH CONFIG_PATH --save-next OUTPUT_PATH [--checkpoint-batches] [--read-only-tools] [--delegate] [--confirm-mcp MCP_PATH --trust-db TRUST_PATH] [--session-db PATH --session ID]
       agentor workflow profiles WORKFLOW_PATH CONFIG_PATH
       agentor workflow snapshot-check PATH
       agentor workflow snapshot-ready PATH
       agentor workflow snapshot-step PATH ID
       agentor workflow snapshot-init --confirm WORKFLOW_PATH OUTPUT_PATH
       agentor auth login [opencodex|openai|openai-compatible|zai|yandex|ollama|llama-cpp] [--name NAME] [--url URL] [--account NAME] [--method key|chatgpt|zai|yandex|env|none] [--env VAR] [--folder ID] [--yc-profile NAME] [--protocol chat-completions|responses|ollama-native]
       agentor auth list [--json]
       agentor auth status [--json]
       agentor auth switch PROVIDER ACCOUNT
       agentor auth logout PROVIDER [ACCOUNT]
       agentor models list [PROVIDER] [--refresh] [--json]
       agentor models use [PROVIDER/MODEL]
       agentor models refresh [PROVIDER] [--json]
       agentor models [PROVIDER] [--refresh] [--json]
       agentor models default PROVIDER/MODEL
       agentor mcp check PATH
       agentor mcp list
       agentor mcp add SERVER --url URL [--global|--local] [--oauth]
       agentor mcp remove SERVER [--global|--local]
       agentor mcp auth SERVER [--global]
       agentor mcp logout SERVER [--global]
       agentor mcp tools SERVER (--trust-workspace|--trust-db PATH) [--cursor CURSOR]
       agentor mcp call SERVER TOOL (--trust-workspace|--trust-db PATH) [--arguments JSON]
       agentor hooks check PATH
       agentor hooks preview CONFIG before-write|after-write PROJECT_PATH
       agentor hooks preview CONFIG task-finished
        agentor git isolated-run TRUST --confirm [--publish [--auto-merge]] [--work-item SESSION_NUMBER ITEM_ID] [--config PATH] [--agent NAME] -- COMMIT_OID ABSOLUTE_CHECKOUT PROMPT PATH [PATH ...]
          agentor git worktree-prepare --trust-workspace --confirm -- COMMIT_OID ABSOLUTE_DESTINATION PATH [PATH ...]
          agentor git worktree-prepare --trust-db PATH --confirm -- COMMIT_OID ABSOLUTE_DESTINATION PATH [PATH ...]
        agentor snapshot preview [--auto-merge] BASE PROPOSED CURRENT PATH [PATH ...]
         agentor snapshot check BASE PROPOSED CURRENT PATH [PATH ...]
         agentor snapshot startup-check COMMIT_TREE SOURCE CHECKOUT PATH [PATH ...]
         agentor git startup-check TRUST -- COMMIT_OID ABSOLUTE_CHECKOUT PATH [PATH ...]
         agentor git startup-apply --trust-workspace --confirm -- COMMIT_OID ABSOLUTE_CHECKOUT PATH [PATH ...]
         agentor git startup-apply --trust-db PATH --confirm -- COMMIT_OID ABSOLUTE_CHECKOUT PATH [PATH ...]
         agentor snapshot apply --confirm [--auto-merge] [--history-db PATH --versions-db PATH --workspace-id ID] BASE PROPOSED CURRENT PATH [PATH ...]
         agentor snapshot recover --confirm --history-db PATH --versions-db PATH --workspace-id ID CURRENT";

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Command {
    Help,
    RenderedHelp(String),
    ProjectSessions {
        json: bool,
    },
    PromptLicenses,
    PromptInspect {
        config: Option<PathBuf>,
        agent: Option<String>,
        show_text: bool,
    },
    Interactive {
        selection: Box<LaunchSession>,
        pick_session: bool,
        config: Option<PathBuf>,
        agent: Option<String>,
        mode: Option<PermissionMode>,
        trust_database: Option<PathBuf>,
        delegate: Option<bool>,
        confirm_delete: bool,
        mcp_config: Option<PathBuf>,
        lsp: Option<PathBuf>,
        embeddings: Option<(String, String)>,
        embeddings_database: Option<PathBuf>,
        journal: Option<JournalOptions>,
        history: Option<Box<HistoryOptions>>,
        memory: Option<Box<MemoryOptions>>,
        write_hooks: Option<PathBuf>,
    },
    Headless {
        images: Vec<PathBuf>,
        config: Option<PathBuf>,
        agent: Option<String>,
        format: Format,
        journal: Option<JournalOptions>,
        prompt: String,
    },
    GitIsolatedRun(Box<IsolatedRunOptions>),
    GitWorktreePrepare {
        trust: GitTrust,
        commit_oid: String,
        destination: PathBuf,
        paths: Vec<SnapshotPath>,
    },
    GitStartupCheck {
        trust: GitTrust,
        commit_oid: String,
        checkout: PathBuf,
        paths: Vec<SnapshotPath>,
    },
    GitStartupApply {
        trust: GitTrust,
        commit_oid: String,
        checkout: PathBuf,
        paths: Vec<SnapshotPath>,
    },
    WorkspaceTrustStatus {
        database: PathBuf,
    },
    WorkspaceTrustSet {
        database: PathBuf,
        decision: WorkspaceTrustDecision,
    },
    SnapshotRecover {
        history: HistoryOptions,
        current: PathBuf,
    },
    Snapshot {
        action: SnapshotAction,
        mode: SnapshotTransferMode,
        base: PathBuf,
        proposed: PathBuf,
        current: PathBuf,
        paths: Vec<SnapshotPath>,
    },
    WorkflowCheck {
        path: PathBuf,
    },
    WorkflowOrder {
        path: PathBuf,
    },
    WorkflowSnapshotCheck {
        path: PathBuf,
    },
    WorkflowSnapshotReady {
        path: PathBuf,
    },
    WorkflowSnapshotStep {
        path: PathBuf,
        id: String,
    },
    WorkflowSnapshotInit {
        workflow: PathBuf,
        output: PathBuf,
    },
    WorkflowStep {
        path: PathBuf,
        id: String,
    },
    WorkflowProfiles {
        workflow: PathBuf,
        config: PathBuf,
    },
    WorkflowRunSnapshot {
        snapshot: PathBuf,
        config: PathBuf,
        output: PathBuf,
        checkpoints: bool,
        read_only_tools: bool,
        delegate: bool,
        mcp: Option<(PathBuf, PathBuf)>,
        journal: Option<JournalOptions>,
    },
    WorkflowRunStep {
        source: WorkflowStepSource,
        config: PathBuf,
        id: String,
    },
    Mcp(crate::mcp::Action),
    Providers(crate::providers::Action),
    ProfilesList {
        path: PathBuf,
    },
    SessionList {
        database: PathBuf,
    },
    SessionQuestion(JournalOptions),
    SessionStatus(JournalOptions),
    SessionQuality(JournalOptions),
    SessionActions(JournalOptions),
    SessionAnswer {
        journal: JournalOptions,
        question_id: QuestionId,
        answer: String,
    },
    SessionResume {
        config: Option<PathBuf>,
        agent: Option<String>,
        format: Format,
        journal: JournalOptions,
    },
    HooksCheck {
        path: PathBuf,
    },
    HooksPreview {
        config: PathBuf,
        event: HookEvent,
    },
}

/// The source of the workspace trust required by a Git command.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum GitTrust {
    Confirmed,
    Stored(PathBuf),
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum WorkflowStepSource {
    Definition(PathBuf),
    Snapshot {
        path: PathBuf,
        save_next: Option<PathBuf>,
    },
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct IsolatedRunOptions {
    pub trust: GitTrust,
    pub mode: SnapshotTransferMode,
    pub publish: bool,
    pub work_item: Option<agentor_runtime::isolated::WorkItemSelection>,
    pub config: Option<PathBuf>,
    pub agent: Option<String>,
    pub commit_oid: String,
    pub checkout: PathBuf,
    pub prompt: String,
    pub paths: Vec<SnapshotPath>,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum SnapshotAction {
    Preview,
    Check,
    StartupCheck,
    Apply { history: Option<HistoryOptions> },
}

pub(crate) use agentor_runtime::application::{HistoryOptions, JournalOptions, MemoryOptions};

pub(crate) fn parse(args: impl IntoIterator<Item = OsString>) -> io::Result<Command> {
    let args: Vec<_> = args.into_iter().collect();
    if let Some(command) = startup::parse(&args)? {
        return Ok(command);
    }
    match args.as_slice() {
        [flag] if flag == "--prompt-licenses" => Ok(Command::PromptLicenses),
        [prompt, inspect, flags @ ..] if prompt == "prompt" && inspect == "inspect" => {
            if flags == ["--help"] {
                return Ok(Command::Help);
            }
            let (config, rest) = config_option(flags)?;
            let (agent, rest) = agent_option(rest)?;
            if !rest.is_empty() && rest != ["--show-text"] {
                return Err(invalid());
            }
            Ok(Command::PromptInspect {
                config,
                agent,
                show_text: !rest.is_empty(),
            })
        }
        [session, list, flags @ ..] if session == "session" && list == "list" => match flags {
            [help] if help == "--help" => Ok(Command::Help),
            [db, database] if db == "--session-db" && !database.is_empty() => {
                Ok(Command::SessionList {
                    database: database.into(),
                })
            }
            _ => Err(invalid()),
        },
        [session, action, flags @ ..]
            if session == "session"
                && matches!(
                    action.to_str(),
                    Some("question" | "status" | "actions" | "quality")
                ) =>
        {
            if flags == ["--help"] {
                return Ok(Command::Help);
            }
            match journal_options(flags)? {
                (Some(options), []) if !options.database.as_os_str().is_empty() => {
                    Ok(match action.to_str() {
                        Some("status") => Command::SessionStatus(options),
                        Some("actions") => Command::SessionActions(options),
                        Some("quality") => Command::SessionQuality(options),
                        _ => Command::SessionQuestion(options),
                    })
                }
                _ => Err(invalid()),
            }
        }
        [session, answer, flags @ ..] if session == "session" && answer == "answer" => {
            if flags == ["--help"] {
                return Ok(Command::Help);
            }
            let (Some(journal), [question, id, separator, answer]) = journal_options(flags)? else {
                return Err(invalid());
            };
            if journal.database.as_os_str().is_empty()
                || journal.id.is_empty()
                || question != "--question"
                || separator != "--"
            {
                return Err(invalid());
            }
            let question_id = id
                .to_str()
                .and_then(|id| id.parse::<u64>().ok())
                .filter(|&id| id != 0)
                .map(QuestionId)
                .ok_or_else(invalid)?;
            Ok(Command::SessionAnswer {
                journal,
                question_id,
                answer: answer.to_str().ok_or_else(invalid)?.to_owned(),
            })
        }
        [run, resume, flags @ ..] if run == "run" && resume == "resume" => {
            if flags.iter().any(|arg| arg == "--help" || arg == "-h") {
                return Ok(Command::Help);
            }
            let (config, rest) = config_option(flags)?;
            let (agent, format, rest) = headless_options(rest)?;
            if format == Format::Text {
                return Err(invalid());
            }
            let (Some(journal), []) = journal_options(rest)? else {
                return Err(invalid());
            };
            if journal.database.as_os_str().is_empty() || journal.id.is_empty() {
                return Err(invalid());
            }
            Ok(Command::SessionResume {
                config,
                agent,
                format,
                journal,
            })
        }
        [workflow, step, path, id]
            if workflow == "workflow" && step == "snapshot-step" && !path.is_empty() =>
        {
            Ok(Command::WorkflowSnapshotStep {
                path: path.into(),
                id: id.to_str().ok_or_else(invalid)?.to_owned(),
            })
        }
        [workflow, step, help]
            if workflow == "workflow" && step == "snapshot-step" && help == "--help" =>
        {
            Ok(Command::Help)
        }
        [workflow, init, confirmation, path, output]
            if workflow == "workflow"
                && init == "snapshot-init"
                && confirmation == "--confirm"
                && !path.is_empty()
                && !output.is_empty() =>
        {
            Ok(Command::WorkflowSnapshotInit {
                workflow: path.into(),
                output: output.into(),
            })
        }
        [workflow, init, help]
            if workflow == "workflow" && init == "snapshot-init" && help == "--help" =>
        {
            Ok(Command::Help)
        }
        [
            workflow,
            run,
            confirmation,
            snapshot,
            config,
            flag,
            output,
            rest @ ..,
        ] if workflow == "workflow"
            && run == "run-snapshot"
            && confirmation == "--confirm"
            && flag == "--save-next"
            && !snapshot.is_empty()
            && !config.is_empty()
            && !output.is_empty() =>
        {
            let mut rest = rest;
            let mut checkpoints = false;
            let mut read_only_tools = false;
            let mut delegate = false;
            let mut mcp = None;
            while let [flag, tail @ ..] = rest {
                match flag.to_str() {
                    Some("--checkpoint-batches") if !checkpoints => checkpoints = true,
                    Some("--read-only-tools") if !read_only_tools => read_only_tools = true,
                    Some("--delegate") if !delegate => delegate = true,
                    Some("--confirm-mcp") if mcp.is_none() => {
                        let [path, flag, db, remaining @ ..] = tail else {
                            return Err(invalid());
                        };
                        if path.is_empty() || flag != "--trust-db" || db.is_empty() {
                            return Err(invalid());
                        }
                        mcp = Some((PathBuf::from(path), PathBuf::from(db)));
                        rest = remaining;
                        continue;
                    }
                    _ => break,
                }
                rest = tail;
            }
            let (journal, rest) = journal_options(rest)?;
            if !rest.is_empty() {
                return Err(invalid());
            }
            Ok(Command::WorkflowRunSnapshot {
                snapshot: snapshot.into(),
                config: config.into(),
                output: output.into(),
                checkpoints,
                read_only_tools,
                delegate,
                mcp,
                journal,
            })
        }
        [workflow, run, confirmation, path, config, id, rest @ ..]
            if workflow == "workflow"
                && matches!(run.to_str(), Some("run-step" | "run-snapshot-step"))
                && confirmation == "--confirm" =>
        {
            if path.is_empty() || config.is_empty() || id.is_empty() {
                return Err(invalid());
            }
            let source = match (run.to_str(), rest) {
                (Some("run-step"), []) => WorkflowStepSource::Definition(path.into()),
                (Some("run-snapshot-step"), []) => WorkflowStepSource::Snapshot {
                    path: path.into(),
                    save_next: None,
                },
                (Some("run-snapshot-step"), [flag, output])
                    if flag == "--save-next" && !output.is_empty() =>
                {
                    WorkflowStepSource::Snapshot {
                        path: path.into(),
                        save_next: Some(output.into()),
                    }
                }
                _ => return Err(invalid()),
            };
            Ok(Command::WorkflowRunStep {
                source,
                config: config.into(),
                id: id.to_str().ok_or_else(invalid)?.to_owned(),
            })
        }
        [workflow, run, help]
            if workflow == "workflow"
                && matches!(
                    run.to_str(),
                    Some("run-step" | "run-snapshot-step" | "run-snapshot")
                )
                && help == "--help" =>
        {
            Ok(Command::Help)
        }
        [workflow, order, path] if workflow == "workflow" && order == "order" => {
            if path == "--help" {
                return Ok(Command::Help);
            }
            if path.is_empty() {
                return Err(invalid());
            }
            Ok(Command::WorkflowOrder { path: path.into() })
        }
        [workflow, profiles, path, config] if workflow == "workflow" && profiles == "profiles" => {
            if path.is_empty() || config.is_empty() {
                return Err(invalid());
            }
            Ok(Command::WorkflowProfiles {
                workflow: path.into(),
                config: config.into(),
            })
        }
        [workflow, profiles, help]
            if workflow == "workflow" && profiles == "profiles" && help == "--help" =>
        {
            Ok(Command::Help)
        }
        [profiles, list, path] if profiles == "profiles" && list == "list" && !path.is_empty() => {
            if path == "--help" {
                return Ok(Command::Help);
            }
            Ok(Command::ProfilesList { path: path.into() })
        }
        [workflow, action, path]
            if workflow == "workflow"
                && matches!(action.to_str(), Some("snapshot-check" | "snapshot-ready")) =>
        {
            if path == "--help" {
                return Ok(Command::Help);
            }
            if path.is_empty() {
                return Err(invalid());
            }
            let path = path.into();
            if action == "snapshot-ready" {
                Ok(Command::WorkflowSnapshotReady { path })
            } else {
                Ok(Command::WorkflowSnapshotCheck { path })
            }
        }
        [hooks, preview, config, event, paths @ ..] if hooks == "hooks" && preview == "preview" => {
            Ok(Command::HooksPreview {
                config: config.into(),
                event: hook_event(event, paths)?,
            })
        }
        [snapshot, preview, rest @ ..] if snapshot == "snapshot" && preview == "preview" => {
            let (mode, rest) = snapshot_mode(rest);
            snapshot_command(SnapshotAction::Preview, mode, rest)
        }
        [snapshot, check, rest @ ..]
            if snapshot == "snapshot"
                && matches!(check.to_str(), Some("check" | "startup-check")) =>
        {
            if rest == ["--help"] {
                return Ok(Command::Help);
            }
            if rest.first().is_some_and(|arg| arg == "--auto-merge") {
                return Err(invalid());
            }
            let action = if check == "startup-check" {
                SnapshotAction::StartupCheck
            } else {
                SnapshotAction::Check
            };
            snapshot_command(action, SnapshotTransferMode::Strict, rest)
        }
        [snapshot, recover, confirm, rest @ ..]
            if snapshot == "snapshot" && recover == "recover" && confirm == "--confirm" =>
        {
            let (Some(history), [current]) = history_options(rest)? else {
                return Err(invalid());
            };
            if current.is_empty() {
                return Err(invalid());
            }
            Ok(Command::SnapshotRecover {
                history,
                current: current.into(),
            })
        }
        [snapshot, apply, confirmation, rest @ ..]
            if snapshot == "snapshot" && apply == "apply" && confirmation == "--confirm" =>
        {
            let (mode, rest) = snapshot_mode(rest);
            let (history, rest) = history_options(rest)?;
            snapshot_command(SnapshotAction::Apply { history }, mode, rest)
        }
        [git, action, flags @ ..] if git == "git" && action == "isolated-run" => {
            parse_isolated_run(flags)
        }
        [git, action, flags @ ..]
            if git == "git"
                && matches!(
                    action.to_str(),
                    Some("startup-check" | "startup-apply" | "worktree-prepare")
                ) =>
        {
            if flags == ["--help"] {
                return Ok(Command::Help);
            }
            let separator = flags
                .iter()
                .position(|arg| arg == "--")
                .ok_or_else(invalid)?;
            let (trust, separator_and_operands) = flags.split_at(separator);
            let trust = if action == "startup-check" {
                trust
            } else {
                match trust {
                    [trust @ .., confirmation] if confirmation == "--confirm" => trust,
                    _ => return Err(invalid()),
                }
            };
            let operands = &separator_and_operands[1..];
            let [commit_oid, target, paths @ ..] = operands else {
                return Err(invalid());
            };
            let target = PathBuf::from(target);
            if !target.is_absolute() || commit_oid.is_empty() {
                return Err(invalid());
            }
            let trust = git_trust(trust)?;
            let commit_oid = commit_oid.to_str().ok_or_else(invalid)?.to_owned();
            let paths = snapshot_paths(paths)?;
            Ok(match action.to_str() {
                Some("worktree-prepare") => Command::GitWorktreePrepare {
                    trust,
                    commit_oid,
                    destination: target,
                    paths,
                },
                Some("startup-apply") => Command::GitStartupApply {
                    trust,
                    commit_oid,
                    checkout: target,
                    paths,
                },
                _ => Command::GitStartupCheck {
                    trust,
                    commit_oid,
                    checkout: target,
                    paths,
                },
            })
        }
        [workspace, status, db, database]
            if workspace == "workspace"
                && status == "trust-status"
                && db == "--trust-db"
                && !database.is_empty() =>
        {
            Ok(Command::WorkspaceTrustStatus {
                database: database.into(),
            })
        }
        [workspace, set, db, database, confirmation, decision]
            if workspace == "workspace"
                && set == "trust-set"
                && db == "--trust-db"
                && !database.is_empty()
                && confirmation == "--confirm" =>
        {
            let decision = match decision.to_str() {
                Some("trusted") => WorkspaceTrustDecision::Trusted,
                Some("untrusted") => WorkspaceTrustDecision::Untrusted,
                _ => return Err(invalid()),
            };
            Ok(Command::WorkspaceTrustSet {
                database: database.into(),
                decision,
            })
        }
        [workspace, action, help]
            if workspace == "workspace"
                && matches!(action.to_str(), Some("trust-status" | "trust-set"))
                && help == "--help" =>
        {
            Ok(Command::Help)
        }
        [workflow, step, path, id]
            if workflow == "workflow" && step == "step" && !path.is_empty() =>
        {
            Ok(Command::WorkflowStep {
                path: path.into(),
                id: id.to_str().ok_or_else(invalid)?.to_owned(),
            })
        }
        [kind, ..] if kind == "auth" || kind == "models" => crate::providers::parse(&args),
        [kind, ..] if kind == "mcp" => crate::mcp::parse(&args),
        [kind, check, path] if (kind == "workflow" || kind == "hooks") && check == "check" => {
            if path == "--help" {
                return Ok(Command::Help);
            }
            if path.is_empty() {
                return Err(invalid());
            }
            Ok(match kind.to_str() {
                Some("hooks") => Command::HooksCheck { path: path.into() },
                _ => Command::WorkflowCheck { path: path.into() },
            })
        }
        [run, rest @ ..] if run == "run" => {
            if rest
                .iter()
                .take_while(|arg| *arg != "--")
                .any(|arg| arg == "--help" || arg == "-h")
            {
                return Ok(Command::Help);
            }
            let (config, rest) = config_option(rest)?;
            let (agent, rest) = agent_option(rest)?;
            let (format, rest) = match rest {
                [flag, ..] if flag == "--format" => {
                    let (_, format, rest) = headless_options(rest)?;
                    (format, rest)
                }
                _ => (Format::Text, rest),
            };
            let (prompt, options) = rest.split_last().ok_or_else(invalid)?;
            let (journal, mut remaining) = journal_options(options)?;
            let mut images = Vec::new();
            while let [flag, path, tail @ ..] = remaining
                && flag == "--image"
                && !path.is_empty()
            {
                images.push(path.into());
                remaining = tail;
            }
            if !(remaining.is_empty() || remaining == ["--"]) || prompt == "--" {
                return Err(invalid());
            }
            if journal.as_ref().is_some_and(|journal| {
                journal.database.as_os_str().is_empty() || journal.id.is_empty()
            }) {
                return Err(invalid());
            }
            Ok(Command::Headless {
                images,
                config,
                agent,
                format,
                journal,
                prompt: prompt
                    .to_str()
                    .filter(|prompt| !prompt.trim().is_empty())
                    .ok_or_else(invalid)?
                    .to_owned(),
            })
        }
        [] => launch::parse(&args),
        [first, ..] if first.to_string_lossy().starts_with('-') => launch::parse(&args),
        _ => Err(invalid()),
    }
}

fn git_trust(flags: &[OsString]) -> io::Result<GitTrust> {
    match flags {
        [flag] if flag == "--trust-workspace" => Ok(GitTrust::Confirmed),
        [flag, database]
            if flag == "--trust-db"
                && !database.is_empty()
                && database != "--trust-workspace"
                && database != "--trust-db" =>
        {
            Ok(GitTrust::Stored(database.into()))
        }
        _ => Err(invalid()),
    }
}

fn headless_options(args: &[OsString]) -> io::Result<(Option<String>, Format, &[OsString])> {
    let (agent, rest) = agent_option(args)?;
    match rest {
        [flag, format, rest @ ..] if flag == "--format" => {
            let format = match format.to_str() {
                Some("text") => Format::Text,
                Some("json") => Format::Json,
                Some("jsonl") => Format::Jsonl,
                _ => return Err(invalid()),
            };
            Ok((agent, format, rest))
        }
        _ => Err(invalid()),
    }
}

fn hook_event(event: &OsString, paths: &[OsString]) -> io::Result<HookEvent> {
    match (event.to_str(), paths) {
        (Some("task-finished"), []) => Ok(HookEvent::TaskFinished),
        (Some(event @ ("before-write" | "after-write")), [path]) => {
            let path = ProjectPath::new(path)
                .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error))?;
            Ok(if event == "before-write" {
                HookEvent::BeforeWrite(path)
            } else {
                HookEvent::AfterWrite(path)
            })
        }
        _ => Err(invalid()),
    }
}

fn snapshot_mode(args: &[OsString]) -> (SnapshotTransferMode, &[OsString]) {
    match args {
        [flag, rest @ ..] if flag == "--auto-merge" => (SnapshotTransferMode::AutoMerge, rest),
        _ => (SnapshotTransferMode::Strict, args),
    }
}

fn snapshot_command(
    action: SnapshotAction,
    mode: SnapshotTransferMode,
    args: &[OsString],
) -> io::Result<Command> {
    let [base, proposed, current, paths @ ..] = args else {
        return Err(invalid());
    };
    Ok(Command::Snapshot {
        action,
        mode,
        base: base.into(),
        proposed: proposed.into(),
        current: current.into(),
        paths: snapshot_paths(paths)?,
    })
}

fn snapshot_paths(paths: &[OsString]) -> io::Result<Vec<SnapshotPath>> {
    if paths.is_empty() {
        return Err(invalid());
    }
    paths
        .iter()
        .map(|path| {
            let path = path.to_str().ok_or_else(invalid)?;
            SnapshotPath::new(path)
                .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error))
        })
        .collect()
}

pub(crate) fn parse_mode(mode: &str) -> Option<PermissionMode> {
    match mode {
        "read-only" => Some(PermissionMode::ReadOnly),
        "read-write" => Some(PermissionMode::ReadWrite),
        "bypass" => Some(PermissionMode::Bypass),
        _ => None,
    }
}

fn parse_isolated_run(flags: &[OsString]) -> io::Result<Command> {
    if flags == ["--help"] {
        return Ok(Command::Help);
    }
    let confirmation = flags
        .iter()
        .position(|arg| arg == "--confirm")
        .ok_or_else(invalid)?;
    let trust = git_trust(&flags[..confirmation])?;
    let remaining = &flags[confirmation + 1..];
    let (publish, mode, remaining) = match remaining {
        [flag, rest @ ..] if flag == "--publish" => {
            let (mode, rest) = snapshot_mode(rest);
            (true, mode, rest)
        }
        _ => (false, SnapshotTransferMode::Strict, remaining),
    };
    let (work_item, remaining) = match remaining {
        [flag, session, item, rest @ ..] if flag == "--work-item" => {
            let session_number = session
                .to_str()
                .and_then(|number| number.parse::<i64>().ok())
                .filter(|number| *number > 0)
                .ok_or_else(invalid)?;
            let item = item
                .to_str()
                .filter(|id| !id.trim().is_empty())
                .ok_or_else(invalid)?;
            (
                Some(agentor_runtime::isolated::WorkItemSelection {
                    session_number,
                    item: agentor_runtime::team::WorkItemId(item.into()),
                }),
                rest,
            )
        }
        [flag, ..] if flag == "--work-item" => return Err(invalid()),
        _ => (None, remaining),
    };
    let (config, remaining) = config_option(remaining)?;
    let (agent, remaining) = agent_option(remaining)?;
    let [separator, commit, checkout, prompt, paths @ ..] = remaining else {
        return Err(invalid());
    };
    let checkout = PathBuf::from(checkout);
    let commit_oid = commit
        .to_str()
        .filter(|value| !value.is_empty())
        .ok_or_else(invalid)?
        .to_owned();
    let prompt = prompt
        .to_str()
        .filter(|value| !value.trim().is_empty())
        .ok_or_else(invalid)?
        .to_owned();
    if separator != "--" || !checkout.is_absolute() {
        return Err(invalid());
    }
    Ok(Command::GitIsolatedRun(Box::new(IsolatedRunOptions {
        trust,
        mode,
        publish,
        work_item,
        config,
        agent,
        commit_oid,
        checkout,
        prompt,
        paths: snapshot_paths(paths)?,
    })))
}

fn config_option(args: &[OsString]) -> io::Result<(Option<PathBuf>, &[OsString])> {
    match args {
        [flag, path, rest @ ..] if flag == "--config" && !path.is_empty() => {
            Ok((Some(path.into()), rest))
        }
        [flag, ..] if flag == "--config" => Err(invalid()),
        _ => Ok((None, args)),
    }
}

fn agent_option(args: &[OsString]) -> io::Result<(Option<String>, &[OsString])> {
    match args {
        [flag, name, rest @ ..] if flag == "--agent" => {
            let name = name
                .to_str()
                .filter(|name| !name.trim().is_empty())
                .ok_or_else(invalid)?;
            Ok((Some(name.to_owned()), rest))
        }
        _ => Ok((None, args)),
    }
}

fn journal_options(args: &[OsString]) -> io::Result<(Option<JournalOptions>, &[OsString])> {
    match args {
        [db, database, session, id, rest @ ..]
            if db == "--session-db" && session == "--session" =>
        {
            Ok((
                Some(JournalOptions {
                    database: database.into(),
                    id: id.to_str().ok_or_else(invalid)?.to_owned(),
                }),
                rest,
            ))
        }
        _ => Ok((None, args)),
    }
}

fn history_options(args: &[OsString]) -> io::Result<(Option<HistoryOptions>, &[OsString])> {
    if !args.first().is_some_and(|flag| flag == "--history-db") {
        return Ok((None, args));
    }
    let [
        _,
        history,
        versions_flag,
        versions,
        workspace_flag,
        id,
        rest @ ..,
    ] = args
    else {
        return Err(invalid());
    };
    if versions_flag != "--versions-db" || workspace_flag != "--workspace-id" {
        return Err(invalid());
    }
    if history == versions {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "file history requires two different database files",
        ));
    }
    let workspace = HistoryWorkspaceId::new(id.to_str().ok_or_else(invalid)?)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error))?;
    Ok((
        Some(HistoryOptions {
            journal_database: history.into(),
            version_database: versions.into(),
            workspace,
        }),
        rest,
    ))
}

fn invalid() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidInput,
        "Usage: agentor [OPTIONS] | agentor <COMMAND> [ARGS]\nRun 'agentor --help' or 'agentor <command> --help' for details.",
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse_run(format: &str, args: &[&str]) -> io::Result<Command> {
        parse(
            ["run", "--config", "config.toml", "--format", format]
                .into_iter()
                .chain(args.iter().copied())
                .map(Into::into),
        )
    }

    #[test]
    fn headless_keeps_the_final_argument_as_the_prompt() -> io::Result<()> {
        for prompt in ["plain prompt", "--session-db", "--session", "--agent"] {
            assert_eq!(
                parse_run("json", &[prompt])?,
                Command::Headless {
                    images: vec![],
                    config: Some("config.toml".into()),
                    agent: None,
                    format: Format::Json,
                    journal: None,
                    prompt: prompt.to_owned(),
                }
            );
        }
        assert_eq!(parse_run("json", &["--help"])?, Command::Help);
        assert!(
            matches!(parse_run("json", &["--", "--help"])?, Command::Headless { prompt, .. } if prompt == "--help")
        );
        let prompt = "--session-db is part of this prompt\n ";
        assert_eq!(
            parse_run(
                "jsonl",
                &[
                    "--session-db",
                    "my sessions.db",
                    "--session",
                    " Case A ",
                    prompt
                ],
            )?,
            Command::Headless {
                images: vec![],
                config: Some("config.toml".into()),
                agent: None,
                format: Format::Jsonl,
                journal: Some(JournalOptions {
                    database: "my sessions.db".into(),
                    id: " Case A ".to_owned(),
                }),
                prompt: prompt.to_owned(),
            }
        );
        Ok(())
    }

    #[test]
    fn headless_run_accepts_an_agent_and_keeps_the_prompt_opaque() -> io::Result<()> {
        let agent = " Ревьюер ";
        let prompt = "--agent";
        assert_eq!(
            parse(
                [
                    "run",
                    "--config",
                    "config.toml",
                    "--agent",
                    agent,
                    "--format",
                    "jsonl",
                    prompt,
                ]
                .map(Into::into),
            )?,
            Command::Headless {
                images: vec![],
                config: Some("config.toml".into()),
                agent: Some(agent.into()),
                format: Format::Jsonl,
                journal: None,
                prompt: prompt.into(),
            }
        );
        Ok(())
    }

    #[test]
    fn headless_commands_reject_malformed_or_misplaced_agent_options() {
        let commands = [
            (&["run"][..], &["prompt"][..]),
            (
                &["run", "resume"][..],
                &["--session-db", "sessions.db", "--session", "fixture"][..],
            ),
        ];
        for (command, tail) in commands {
            for flags in [
                &["--config", "config.toml", "--agent", "--format", "json"][..],
                &["--config", "config.toml", "--agent", "", "--format", "json"],
                &[
                    "--config",
                    "config.toml",
                    "--agent",
                    " \t",
                    "--format",
                    "json",
                ],
                &[
                    "--config",
                    "config.toml",
                    "--agent",
                    "one",
                    "--agent",
                    "two",
                    "--format",
                    "json",
                ],
                &[
                    "--config",
                    "config.toml",
                    "--format",
                    "json",
                    "--agent",
                    "one",
                ],
                &[
                    "--agent",
                    "one",
                    "--config",
                    "config.toml",
                    "--format",
                    "json",
                ],
            ] {
                let args = command.iter().chain(flags).chain(tail).copied();
                assert_eq!(
                    parse(args.map(Into::into)).unwrap_err().kind(),
                    io::ErrorKind::InvalidInput,
                    "{command:?} {flags:?}",
                );
            }
        }
    }

    #[test]
    fn headless_requires_a_prompt_and_at_most_one_complete_session_pair() {
        for args in [
            &[][..],
            &[" \t"],
            &["--session-db", "sessions.db", "prompt"],
            &["--session", "fixture", "prompt"],
            &["--session-db", "sessions.db", "--session", "fixture"],
            &["--session-db", "sessions.db", "--session", "", "prompt"],
            &["--session-db", "", "--session", "fixture", "prompt"],
            &[
                "--session-db",
                "sessions.db",
                "--session",
                "fixture",
                "--session-db",
                "other.db",
                "--session",
                "other",
                "prompt",
            ],
            &[
                "--session-db",
                "sessions.db",
                "--session",
                "fixture",
                "--session",
                "other",
                "prompt",
            ],
        ] {
            assert_eq!(
                parse_run("json", args).unwrap_err().kind(),
                io::ErrorKind::InvalidInput
            );
        }
    }

    #[test]
    fn session_list_accepts_a_database_path_or_help() -> io::Result<()> {
        assert_eq!(
            parse(["session", "list", "--help"].map(Into::into))?,
            Command::Help
        );
        for database in ["my records/сессии.db", "--help"] {
            assert_eq!(
                parse(["session", "list", "--session-db", database].map(Into::into))?,
                Command::SessionList {
                    database: database.into(),
                }
            );
        }
        Ok(())
    }

    #[cfg(any(unix, windows))]
    #[test]
    fn session_list_preserves_non_unicode_paths() -> io::Result<()> {
        #[cfg(unix)]
        let database = {
            use std::os::unix::ffi::OsStringExt;
            OsString::from_vec(b"sessions-\xff.db".to_vec())
        };
        #[cfg(windows)]
        let database = {
            use std::os::windows::ffi::OsStringExt;
            OsString::from_wide(&[0xD800])
        };
        let args = ["session", "list", "--session-db"].map(Into::into);
        assert_eq!(
            parse(args.into_iter().chain([database.clone()]))?,
            Command::SessionList {
                database: database.into(),
            }
        );
        Ok(())
    }

    #[test]
    fn session_list_requires_exactly_one_ordered_database_option() {
        for flags in [
            &[][..],
            &["--session-db"],
            &["--session-db", ""],
            &["sessions.db", "--session-db"],
            &["--session-db=sessions.db"],
            &["--help", "extra"],
            &["--session-db", "sessions.db", "extra"],
            &["--session-db", "sessions.db", "--session-db", "other.db"],
            &["--session-db", "sessions.db", "--session", "fixture"],
            &["--config", "config.toml", "--session-db", "sessions.db"],
        ] {
            let args = ["session", "list"].into_iter().chain(flags.iter().copied());
            assert_eq!(
                parse(args.map(Into::into)).unwrap_err().kind(),
                io::ErrorKind::InvalidInput,
                "{flags:?}"
            );
        }
    }

    #[test]
    fn session_answer_keeps_one_opaque_unicode_argument() -> io::Result<()> {
        assert_eq!(
            parse(["session", "answer", "--help"].map(Into::into))?,
            Command::Help
        );
        for answer in ["", "  \t", "  Ответ 🦀\n ", "--help", "--"] {
            assert_eq!(
                parse(
                    [
                        "session",
                        "answer",
                        "--session-db",
                        "my sessions.db",
                        "--session",
                        " Case A ",
                        "--question",
                        "18446744073709551615",
                        "--",
                        answer,
                    ]
                    .map(Into::into),
                )?,
                Command::SessionAnswer {
                    journal: JournalOptions {
                        database: "my sessions.db".into(),
                        id: " Case A ".into(),
                    },
                    question_id: QuestionId(u64::MAX),
                    answer: answer.into(),
                }
            );
        }
        Ok(())
    }

    #[test]
    fn session_answer_requires_a_session_pair_question_id_and_separator() {
        let parse_answer = |flags: &[&str]| {
            parse(
                ["session", "answer"]
                    .into_iter()
                    .chain(flags.iter().copied())
                    .map(Into::into),
            )
        };
        for pair in [
            &[][..],
            &["--session-db", "sessions.db"],
            &["--session-db", "", "--session", "fixture"],
            &["--session-db", "sessions.db", "--session", ""],
        ] {
            let flags = [pair, &["--question", "1", "--", "answer"]].concat();
            assert_eq!(
                parse_answer(&flags).unwrap_err().kind(),
                io::ErrorKind::InvalidInput
            );
        }

        let pair = ["--session-db", "sessions.db", "--session", "fixture"];
        for suffix in [
            &["--question", "0", "--", "answer"][..],
            &["--question", "-1", "--", "answer"],
            &["--question", "18446744073709551616", "--", "answer"],
            &["--question", " ", "--", "answer"],
            &["--question", "1", "answer"],
            &["--question", "1", "--"],
            &["--question", "1", "--", "answer", "extra"],
        ] {
            let flags = [pair.as_slice(), suffix].concat();
            assert_eq!(
                parse_answer(&flags).unwrap_err().kind(),
                io::ErrorKind::InvalidInput
            );
        }
    }

    fn parse_resume(flags: &[&str]) -> io::Result<Command> {
        parse(
            ["run", "resume"]
                .into_iter()
                .chain(flags.iter().copied())
                .map(Into::into),
        )
    }

    #[test]
    fn session_resume_accepts_both_headless_formats() -> io::Result<()> {
        assert_eq!(parse_resume(&["--help"])?, Command::Help);
        for (name, format) in [("json", Format::Json), ("jsonl", Format::Jsonl)] {
            assert_eq!(
                parse_resume(&[
                    "--config",
                    "my config.toml",
                    "--format",
                    name,
                    "--session-db",
                    "my sessions.db",
                    "--session",
                    " Сессия 🦀 ",
                ])?,
                Command::SessionResume {
                    config: Some("my config.toml".into()),
                    agent: None,
                    format,
                    journal: JournalOptions {
                        database: "my sessions.db".into(),
                        id: " Сессия 🦀 ".into(),
                    },
                }
            );
        }
        Ok(())
    }

    #[test]
    fn session_resume_accepts_an_agent_before_format() -> io::Result<()> {
        assert_eq!(
            parse_resume(&[
                "--config",
                "config.toml",
                "--agent",
                "Reviewer",
                "--format",
                "json",
                "--session-db",
                "sessions.db",
                "--session",
                "fixture",
            ])?,
            Command::SessionResume {
                config: Some("config.toml".into()),
                agent: Some("Reviewer".into()),
                format: Format::Json,
                journal: JournalOptions {
                    database: "sessions.db".into(),
                    id: "fixture".into(),
                },
            }
        );
        Ok(())
    }

    #[test]
    fn session_resume_requires_all_options_and_rejects_a_prompt() {
        let flags = [
            "--config",
            "config.toml",
            "--format",
            "jsonl",
            "--session-db",
            "sessions.db",
            "--session",
            "fixture",
        ];
        assert!(matches!(
            parse_resume(&flags[2..]),
            Ok(Command::SessionResume { config: None, .. })
        ));
        for index in (2..flags.len()).step_by(2) {
            let mut incomplete = flags.to_vec();
            incomplete.drain(index..index + 2);
            assert_eq!(
                parse_resume(&incomplete).unwrap_err().kind(),
                io::ErrorKind::InvalidInput
            );
        }
        for (index, value) in [(1, ""), (3, "text"), (5, ""), (7, "")] {
            let mut invalid_flags = flags;
            invalid_flags[index] = value;
            assert_eq!(
                parse_resume(&invalid_flags).unwrap_err().kind(),
                io::ErrorKind::InvalidInput
            );
        }
        for extra in [&["prompt"][..], &["--", "prompt"], &["--session", "other"]] {
            let extra_flags = [flags.as_slice(), extra].concat();
            assert_eq!(
                parse_resume(&extra_flags).unwrap_err().kind(),
                io::ErrorKind::InvalidInput
            );
        }
    }

    const WORKTREE_DESTINATION: &str = if cfg!(windows) {
        r"C:\worktrees\local test"
    } else {
        "/worktrees/local test"
    };

    fn parse_git_transfer(action: &str, args: &[&str]) -> io::Result<Command> {
        parse(
            ["git", action]
                .into_iter()
                .chain(args.iter().copied())
                .map(Into::into),
        )
    }

    #[test]
    fn git_startup_apply_accepts_both_trust_sources_and_help() -> io::Result<()> {
        assert_eq!(
            parse_git_transfer("startup-apply", &["--help"])?,
            Command::Help
        );
        let database = "my records/решения.db";
        for (flags, trust) in [
            (&["--trust-workspace"][..], GitTrust::Confirmed),
            (&["--trust-db", database], GitTrust::Stored(database.into())),
        ] {
            let args = [
                flags,
                &[
                    "--confirm",
                    "--",
                    "oid",
                    WORKTREE_DESTINATION,
                    "one.txt",
                    "nested/two.txt",
                ],
            ]
            .concat();
            assert_eq!(
                parse_git_transfer("startup-apply", &args)?,
                Command::GitStartupApply {
                    trust,
                    commit_oid: "oid".into(),
                    checkout: WORKTREE_DESTINATION.into(),
                    paths: ["one.txt", "nested/two.txt"]
                        .map(|path| SnapshotPath::new(path).unwrap())
                        .into(),
                }
            );
        }
        Ok(())
    }

    #[test]
    fn isolated_run_requires_confirmation_and_publication_is_explicit() -> io::Result<()> {
        for (flags, expected) in [
            (
                &["--confirm"][..],
                Some((false, SnapshotTransferMode::Strict)),
            ),
            (
                &["--confirm", "--publish", "--auto-merge"][..],
                Some((true, SnapshotTransferMode::AutoMerge)),
            ),
            (&["--publish"][..], None),
            (&["--confirm", "--auto-merge"][..], None),
        ] {
            let result = parse_git_transfer(
                "isolated-run",
                &[
                    &["--trust-workspace"][..],
                    flags,
                    &["--", "oid", WORKTREE_DESTINATION, "Edit file", "file.txt"],
                ]
                .concat(),
            );
            if let Some((publish, mode)) = expected {
                assert!(
                    matches!(result?, Command::GitIsolatedRun(options) if options.publish == publish && options.mode == mode)
                );
            } else {
                assert!(result.is_err());
            }
        }
        Ok(())
    }

    #[test]
    fn isolated_work_item_selects_a_numbered_session_without_implying_publication() -> io::Result<()>
    {
        for number in ["14", "0", "-1", "invalid"] {
            let result = parse_git_transfer(
                "isolated-run",
                &[
                    "--trust-workspace",
                    "--confirm",
                    "--work-item",
                    number,
                    "task-1",
                    "--",
                    "oid",
                    WORKTREE_DESTINATION,
                    "Edit file",
                    "file.txt",
                ],
            );
            if number == "14" {
                assert!(matches!(result?, Command::GitIsolatedRun(options)
                    if !options.publish && options.work_item.as_ref().is_some_and(|selection| selection.session_number == 14 && selection.item.0 == "task-1")));
            } else {
                assert!(result.is_err());
            }
        }
        Ok(())
    }

    #[test]
    fn git_worktree_prepare_accepts_both_trust_sources_and_help() -> io::Result<()> {
        let action = "worktree-prepare";
        let database = "my records/решения.db";
        assert_eq!(parse_git_transfer(action, &["--help"])?, Command::Help);
        for (flags, trust) in [
            (&["--trust-workspace"][..], GitTrust::Confirmed),
            (&["--trust-db", database], GitTrust::Stored(database.into())),
        ] {
            let args = [
                flags,
                &[
                    "--confirm",
                    "--",
                    "oid",
                    WORKTREE_DESTINATION,
                    "nested/два.txt",
                    "--help",
                ],
            ]
            .concat();
            assert_eq!(
                parse_git_transfer(action, &args)?,
                Command::GitWorktreePrepare {
                    trust,
                    commit_oid: "oid".into(),
                    destination: WORKTREE_DESTINATION.into(),
                    paths: ["nested/два.txt", "--help"]
                        .map(|path| SnapshotPath::new(path).unwrap())
                        .into(),
                }
            );
        }
        Ok(())
    }

    #[test]
    fn git_transfer_writes_require_trust_confirmation_and_separator() {
        for action in ["startup-apply", "worktree-prepare"] {
            for flags in [
                &["--trust-workspace", "--"][..],
                &["--trust-db", "trust.db", "--"],
                &["--trust-db", "--confirm", "--"],
                &["--confirm", "--trust-workspace", "--"],
                &["--trust-workspace", "--confirm", "extra", "--"],
                &["--trust-workspace", "--confirm", "--confirm", "--"],
                &["--trust-workspace", "--confirm"],
                &["--confirm", "--"],
            ] {
                let args = [flags, &["oid", WORKTREE_DESTINATION, "file.txt"]].concat();
                assert_eq!(
                    parse_git_transfer(action, &args).unwrap_err().kind(),
                    io::ErrorKind::InvalidInput,
                    "{action} {args:?}"
                );
            }
        }
    }

    #[test]
    fn git_transfer_commands_share_operand_validation() -> io::Result<()> {
        let operands = ["oid", WORKTREE_DESTINATION, "file.txt"];
        let check_flags = &["--trust-workspace", "--"][..];
        let apply_flags = &["--trust-workspace", "--confirm", "--"][..];
        assert_eq!(
            parse_git_transfer("startup-check", &[check_flags, &operands].concat())?,
            Command::GitStartupCheck {
                trust: GitTrust::Confirmed,
                commit_oid: "oid".into(),
                checkout: WORKTREE_DESTINATION.into(),
                paths: vec![SnapshotPath::new("file.txt").unwrap()],
            }
        );
        assert_eq!(
            parse_git_transfer("startup-check", &[apply_flags, &operands].concat())
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidInput
        );
        for (action, flags) in [
            ("startup-check", check_flags),
            ("startup-apply", apply_flags),
            ("worktree-prepare", apply_flags),
        ] {
            for operands in [
                &["oid", WORKTREE_DESTINATION][..],
                &["", WORKTREE_DESTINATION, "file.txt"],
                &["oid", "relative", "file.txt"],
                &["oid", WORKTREE_DESTINATION, "../file.txt"],
            ] {
                assert_eq!(
                    parse_git_transfer(action, &[flags, operands].concat())
                        .unwrap_err()
                        .kind(),
                    io::ErrorKind::InvalidInput,
                    "{action} {operands:?}"
                );
            }
        }
        Ok(())
    }

    #[test]
    fn workspace_trust_commands_keep_the_database_and_explicit_decision() -> io::Result<()> {
        let database = "my records/решения.db";
        assert_eq!(
            parse(["workspace", "trust-status", "--trust-db", database].map(Into::into))?,
            Command::WorkspaceTrustStatus {
                database: database.into(),
            }
        );
        for (value, decision) in [
            ("trusted", WorkspaceTrustDecision::Trusted),
            ("untrusted", WorkspaceTrustDecision::Untrusted),
        ] {
            assert_eq!(
                parse(
                    [
                        "workspace",
                        "trust-set",
                        "--trust-db",
                        database,
                        "--confirm",
                        value,
                    ]
                    .map(Into::into),
                )?,
                Command::WorkspaceTrustSet {
                    database: database.into(),
                    decision,
                }
            );
        }
        for args in [
            &["workspace", "--help"][..],
            &["workspace", "trust-status", "--help"],
            &["workspace", "trust-set", "--help"],
        ] {
            assert_eq!(parse(args.iter().copied().map(Into::into))?, Command::Help);
        }
        Ok(())
    }

    #[test]
    fn workspace_trust_commands_reject_incomplete_or_extra_arguments() {
        for (action, flags) in [
            ("trust-status", &[][..]),
            ("trust-status", &["--trust-db"]),
            ("trust-status", &["--trust-db", ""]),
            ("trust-status", &["--trust-db", "trust.db", "extra"]),
            ("trust-set", &["--confirm", "trusted"]),
            ("trust-set", &["--trust-db", "trust.db", "trusted"]),
            ("trust-set", &["--trust-db", "trust.db", "--confirm"]),
            ("trust-set", &["--trust-db", "", "--confirm", "trusted"]),
            ("trust-set", &["--trust-db", "trust.db", "--confirm", ""]),
            (
                "trust-set",
                &["--trust-db", "trust.db", "--confirm", "Trusted"],
            ),
            (
                "trust-set",
                &["--trust-db", "trust.db", "--confirm", "trusted", "extra"],
            ),
        ] {
            let args = ["workspace", action]
                .into_iter()
                .chain(flags.iter().copied());
            assert_eq!(
                parse(args.map(Into::into)).unwrap_err().kind(),
                io::ErrorKind::InvalidInput,
                "{action} {flags:?}",
            );
        }
    }

    #[test]
    fn write_hooks_are_explicit_and_interactive() -> io::Result<()> {
        let command = parse(
            [
                "--config",
                "config.toml",
                "--mode",
                "bypass",
                "--write-hooks",
                "my hooks.toml",
            ]
            .map(Into::into),
        )?;
        assert!(
            matches!(command, Command::Interactive { mode: Some(PermissionMode::Bypass), write_hooks: Some(path), .. } if path == std::path::Path::new("my hooks.toml"))
        );
        assert!(parse(["--config", "config.toml", "--write-hooks"].map(Into::into)).is_err());
        assert!(
            parse(
                [
                    "run",
                    "--config",
                    "config.toml",
                    "--format",
                    "json",
                    "prompt",
                    "--write-hooks",
                    "hooks.toml"
                ]
                .map(Into::into)
            )
            .is_err()
        );
        Ok(())
    }

    #[test]
    fn workflow_check_requires_one_path_and_no_configuration() -> io::Result<()> {
        assert_eq!(
            parse(["workflow", "check", "workflows/my feature.toml"].map(Into::into))?,
            Command::WorkflowCheck {
                path: "workflows/my feature.toml".into(),
            }
        );
        assert_eq!(
            parse(["workflow", "check", "--help"].map(Into::into))?,
            Command::Help
        );
        for invalid in [
            &["workflow", "check"][..],
            &["workflow", "check", ""],
            &["workflow", "check", "workflow.toml", "extra"],
            &["workflow", "run", "workflow.toml"],
        ] {
            assert!(parse(invalid.iter().copied().map(Into::into)).is_err());
        }
        Ok(())
    }

    #[test]
    fn memory_requires_an_explicit_database_and_one_supported_scope() {
        let parse_interactive = |flags: &[&str]| {
            parse(
                ["--config", "agentor.toml"]
                    .into_iter()
                    .chain(flags.iter().copied())
                    .map(Into::into),
            )
        };
        assert!(matches!(
            parse_interactive(&[]).unwrap(),
            Command::Interactive { memory: None, .. }
        ));
        for invalid in [
            &["--memory-db", "memory.db"][..],
            &["--memory-scope", "user"],
            &["--memory-db", "memory.db", "--memory-scope", "project:"],
            &["--memory-db", "memory.db", "--memory-scope", "team:one"],
            &[
                "--memory-db",
                "memory.db",
                "--memory-scope",
                "user",
                "--memory-scope",
                "project:one",
            ],
        ] {
            assert!(parse_interactive(invalid).is_err());
        }
        assert!(matches!(
            parse_interactive(&["--memory-db", "memory.db", "--memory-scope", "user"]).unwrap(),
            Command::Interactive {
                mode: None,
                memory: Some(memory),
                ..
            } if memory.scope == MemoryScope::User
        ));
        assert!(matches!(
            parse_interactive(&[
                "--mode", "read-write", "--session-db", "sessions.db", "--session", "fixture",
                "--history-db", "history.db", "--versions-db", "versions.db", "--workspace-id", "tree",
                "--memory-db", "memory.db", "--memory-scope", "project:Project A ",
            ]).unwrap(),
            Command::Interactive {
                mode: Some(PermissionMode::ReadWrite),
                journal: Some(_),
                history: Some(_),
                memory: Some(memory),
                ..
            } if matches!(&memory.scope, MemoryScope::Project(project) if project.as_str() == "Project A ")
                && memory.database == std::path::Path::new("memory.db")
        ));
        for database in ["sessions.db", "history.db", "versions.db"] {
            let error = parse_interactive(&[
                "--session-db",
                "sessions.db",
                "--session",
                "fixture",
                "--history-db",
                "history.db",
                "--versions-db",
                "versions.db",
                "--workspace-id",
                "tree",
                "--memory-db",
                database,
                "--memory-scope",
                "user",
            ])
            .unwrap_err();
            assert_eq!(
                error.to_string(),
                "memory requires a separate database file"
            );
        }
        assert!(
            parse(
                [
                    "run",
                    "--config",
                    "agentor.toml",
                    "--format",
                    "json",
                    "hello",
                    "--memory-db",
                    "memory.db",
                    "--memory-scope",
                    "user",
                ]
                .into_iter()
                .map(Into::into)
            )
            .is_err()
        );
    }
}
