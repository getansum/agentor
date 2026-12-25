use std::{io, path::PathBuf};

use serde::Deserialize;
use serde_json::{Value, json};

use super::decode;

fn launch_definitions(foreground_only: bool) -> [Value; 2] {
    let guidance = if foreground_only {
        "Foreground checks only; no background or PTY."
    } else {
        "Background independent work; process_wait only when blocked."
    };
    let mut tools = [
        json!({"name":"exec","description":format!("Run an absolute executable without a shell, in the session workspace. Not sandboxed. Read and search files with read, grep and glob instead, also outside the workspace. Avoid prompts; use git --no-pager. {guidance} May need approval."),"parameters":{
            "type":"object","required":["program","args"],"additionalProperties":false,
            "properties":{"program":{"type":"string"},"args":{"type":"array","items":{"type":"string"}},"background":{"type":"boolean"},"pty":{"type":"boolean","description":"Defaults to false. Set true only when the command needs a terminal."}}
        }}),
        json!({"name":"shell","description":format!("Run commands (default {}). Every call already starts in the session workspace: use relative paths and do not cd there first. Not sandboxed. Read and search files with read, grep and glob instead, also outside the workspace. Avoid prompts and pagers. {guidance} May need approval.", default_shell_name()),"parameters":{
            "type":"object","required":["script"],"additionalProperties":false,
            "properties":{"shell":{"type":"string","description":"Optional absolute path to a supported shell executable."},"script":{"type":"string"},"background":{"type":"boolean"},"pty":{"type":"boolean","description":"Defaults to false. Set true only when the command needs a terminal."}}
        }}),
    ];
    if foreground_only {
        for tool in &mut tools {
            if let Some(properties) = tool["parameters"]["properties"].as_object_mut() {
                properties.remove("background");
                properties.remove("pty");
            }
        }
    }
    tools
}

pub fn foreground_definitions() -> [Value; 2] {
    launch_definitions(true)
}

pub fn definitions() -> [Value; 8] {
    let [exec, shell] = launch_definitions(false);
    [
        exec,
        shell,
        process_definition(
            "process_status",
            "Get background state, elapsed_ms and final exit metadata without output. Do not poll.",
        ),
        process_definition(
            "process_output",
            "Inspect live output tails, repeated lines and inactivity, or a finished command's captured output.",
        ),
        json!({"name":"process_wait","description":"Wait for the first process result (id, also) or wait_yielded. On review_progress inspect process_output and decide whether to wait, diagnose or stop. Do not poll.","parameters":{
            "type":"object","required":["id"],"additionalProperties":false,"properties":{"id":{"type":"integer","minimum":0},"also":{"type":"array","maxItems":15,"items":{"type":"integer","minimum":0}}}
        }}),
        process_definition(
            "process_stop",
            "Request cancellation of a background command.",
        ),
        json!({"name":"process_input","description":"Write text to a live PTY started by the model in this session.","parameters":{
            "type":"object","required":["id","text"],"additionalProperties":false,
            "properties":{"id":{"type":"integer","minimum":0},"text":{"type":"string"}}
        }}),
        json!({"name":"process_resize","description":"Resize a live PTY in rows and columns.","parameters":{
            "type":"object","required":["id","rows","columns"],"additionalProperties":false,
            "properties":{"id":{"type":"integer","minimum":0},"rows":{"type":"integer","minimum":1,"maximum":512},"columns":{"type":"integer","minimum":1,"maximum":512}}
        }}),
    ]
}

fn process_definition(name: &str, description: &str) -> Value {
    json!({"name":name,"description":description,"parameters":{
        "type":"object","required":["id"],"additionalProperties":false,"properties":{"id":{"type":"integer","minimum":0}}
    }})
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Exec {
    pub program: PathBuf,
    pub args: Vec<String>,
    #[serde(default)]
    pub background: bool,
    #[serde(default)]
    pub pty: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Shell {
    pub shell: Option<PathBuf>,
    pub script: String,
    #[serde(default)]
    pub background: bool,
    #[serde(default)]
    pub pty: bool,
}

/// A command request. The host resolves, authorizes and journals its execution.
pub enum Command {
    Exec(Exec),
    Shell(Shell),
}

impl Command {
    pub fn parse(name: &str, args: Value) -> io::Result<Self> {
        match name {
            "exec" => decode(args).map(Self::Exec),
            "shell" => {
                let mut shell: Shell = decode(args)?;
                if shell
                    .shell
                    .as_deref()
                    .is_some_and(|path| path.as_os_str().is_empty())
                {
                    shell.shell = None;
                    agentor_diagnostics::info!(
                        event = "tool_arguments_adjusted",
                        tool = "shell",
                        field = "shell",
                        reason = "empty_default"
                    );
                }
                Ok(Self::Shell(shell))
            }
            _ => Err(io::Error::new(io::ErrorKind::InvalidInput, "unknown tool")),
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ProcessArgs {
    id: usize,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WaitArgs {
    id: usize,
    #[serde(default)]
    also: Vec<usize>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Input {
    pub id: usize,
    pub text: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Resize {
    pub id: usize,
    pub rows: u16,
    pub columns: u16,
}

pub enum Process {
    Status(usize),
    Output(usize),
    Wait(usize, Vec<usize>),
    Stop(usize),
    Input(Input),
    Resize(Resize),
}

impl Process {
    pub fn handles(name: &str) -> bool {
        matches!(
            name,
            "process_status"
                | "process_output"
                | "process_wait"
                | "process_stop"
                | "process_input"
                | "process_resize"
        )
    }

    pub fn parse(name: &str, args: Value) -> io::Result<Self> {
        Ok(match name {
            "process_status" => Self::Status(decode::<ProcessArgs>(args)?.id),
            "process_output" => Self::Output(decode::<ProcessArgs>(args)?.id),
            "process_wait" => {
                let WaitArgs { id, also } = decode(args)?;
                if also.len() > 15 {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "at most 16 process dependencies",
                    ));
                }
                Self::Wait(id, also)
            }
            "process_stop" => Self::Stop(decode::<ProcessArgs>(args)?.id),
            "process_input" => {
                let input: Input = decode(args)?;
                if input.text.len() > 4096 {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "terminal input exceeds 4096 bytes",
                    ));
                }
                Self::Input(input)
            }
            "process_resize" => {
                let size: Resize = decode(args)?;
                if !(1..=512).contains(&size.rows) || !(1..=512).contains(&size.columns) {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "terminal dimensions must be between 1 and 512",
                    ));
                }
                Self::Resize(size)
            }
            _ => return Err(io::Error::new(io::ErrorKind::InvalidInput, "unknown tool")),
        })
    }
}

pub const fn default_shell_name() -> &'static str {
    if cfg!(windows) {
        "Windows PowerShell"
    } else {
        "POSIX sh"
    }
}
