//! Discoverable project-session entry points and scoped help.

use std::{ffi::OsString, io};

use super::{Command, USAGE, invalid, launch};

pub(crate) const SHORT_HELP: &str = "Agentor — coding assistant

Usage: agentor [OPTIONS] | agentor <COMMAND> [ARGS]

  agentor                    Open the last selected session, or start the first
  agentor new                Start a new session
  agentor sessions           List sessions in this project
  agentor resume [ID]        Choose or reopen a session (--last skips the picker)
  agentor fork <ID>          Copy a session into a new conversation
  agentor run <PROMPT>       Run without the interactive client
  agentor auth login         Connect OpenAI, opencodex, Yandex AI Studio, Ollama, llama.cpp or a custom endpoint
  agentor models list        Show models from all connections
  agentor models use         Choose the default model

  agentor diagnostics show   Show the latest anonymized report (--include-content for private data)
  agentor diagnostics clear  Delete local diagnostics

Launch options: --config PATH, --agent NAME, --mode MODE
Diagnostics: agentor diagnostics status | agentor diagnostics set off|standard|full
Put --diagnostics=off, --diagnostics=standard or --diagnostics=full first for this run.
Full stores potentially sensitive prompts and files locally.

Run 'agentor <command> --help' for command details. See 'agentor new --help' for launch options.";

pub(crate) fn parse(args: &[OsString]) -> io::Result<Option<Command>> {
    if args == ["--help"] || args == ["-h"] {
        return Ok(Some(Command::Help));
    }
    let Some((first, rest)) = args.split_first() else {
        return Ok(None);
    };
    if matches!(first.to_str(), Some("new" | "sessions" | "resume" | "fork")) {
        return launch::parse(args).map(Some);
    }
    const GROUPS: &[&str] = &[
        "run",
        "auth",
        "models",
        "session",
        "workspace",
        "git",
        "snapshot",
        "workflow",
        "mcp",
        "hooks",
        "profiles",
        "prompt",
    ];
    let Some(group) = GROUPS.iter().copied().find(|group| first == group) else {
        return Ok(None);
    };
    if matches!(rest, [help] if help == "--help" || help == "-h") {
        return Ok(Some(Command::Help));
    }
    if let [action, help] = rest
        && (help == "--help" || help == "-h")
        && let Some(action) = action.to_str()
        && reference(&format!("{group} {action}")).is_some()
    {
        return Ok(Some(Command::Help));
    }
    Ok(None)
}

pub(crate) fn number(text: &str) -> io::Result<i64> {
    text.strip_prefix('#')
        .unwrap_or(text)
        .parse()
        .ok()
        .filter(|number| *number > 0)
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "Expected a positive session number. Run 'agentor sessions'.",
            )
        })
}

pub(crate) fn legacy_help(args: &[OsString]) -> String {
    command_key(args)
        .and_then(|key| command_help(&key))
        .unwrap_or_else(|| SHORT_HELP.to_owned())
}

pub(crate) fn parse_diagnostic(args: &[OsString], error: io::Error) -> io::Error {
    if error.to_string() == invalid().to_string()
        && let Some(help) = command_key(args).and_then(|key| reference(&key))
    {
        return io::Error::new(error.kind(), help);
    }
    error
}

fn command_key(args: &[OsString]) -> Option<String> {
    let group = args.first()?.to_str()?;
    if let Some(action) = args.get(1).and_then(|arg| arg.to_str())
        && !action.is_empty()
        && action.bytes().all(|c| c.is_ascii_lowercase() || c == b'-')
    {
        let key = format!("{group} {action}");
        if reference(&key).is_some() {
            return Some(key);
        }
    }
    Some(group.to_owned())
}

fn command_help(command: &str) -> Option<String> {
    let mut help = reference(command)?;
    let note = match command {
        "models" | "models list" => {
            "Run 'agentor models list' for all connections or 'agentor models list office' for one. 'agentor models' is shorthand for the full list."
        }
        "models use" => {
            "Omit the model to choose interactively, or pass a full name from 'agentor models list'."
        }
        "session answer" => "Pass one argument after --. An empty argument skips the question.",
        "prompt" => {
            "Run 'agentor --prompt-licenses' to see sources and licenses for built-in prompts."
        }
        "run" => {
            "Run without opening the terminal client. The default output is text.\nExample: agentor run --format json \"Check the build\""
        }
        "run resume" => "Continue a saved turn after answering or skipping its question.",
        "snapshot recover" => {
            "Use the original history and version databases, workspace ID and destination. Record confirmed changes for Undo without replaying writes. Unknown outcomes require manual review and return a nonzero exit code."
        }
        "workspace" => "Read or record trust for the current working tree.",
        "mcp" => {
            "Add or remove a project server by default. Use --global for all projects or --local for this machine's project settings. Use auth to sign in with OAuth."
        }
        "git" => {
            "Run from the trusted worktree root. --trust-workspace applies to this run; --trust-db PATH uses a saved decision."
        }
        "git worktree-prepare" => {
            "--confirm approves creating a detached worktree and transferring the listed paths. Supply the full commit ID."
        }
        _ => "",
    };
    if !note.is_empty() {
        help.push_str("\n\n");
        help.push_str(note);
    }
    Some(help)
}

fn reference(command: &str) -> Option<String> {
    let prefix = format!("agentor {command} ");
    let lines = USAGE
        .lines()
        .map(str::trim)
        .filter(|line| line.starts_with(&prefix) || *line == prefix.trim_end())
        .collect::<Vec<_>>();
    if lines.is_empty() {
        return None;
    }
    Some(format!("Usage:\n  {}", lines.join("\n  ")))
}
