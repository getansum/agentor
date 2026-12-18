use std::{io, path::PathBuf};

use serde::Deserialize;
use serde_json::{Value, json};

use super::decode;

pub fn definitions() -> [Value; 8] {
    [
        json!({"name":"exec","description":"Run a local executable from the workspace without a shell. Use non-interactive arguments unless interaction is needed; for Git, put --no-pager before the subcommand. Requires an absolute program path and may require user approval.","parameters":{
            "type":"object","required":["program","args"],"additionalProperties":false,
            "properties":{"program":{"type":"string"},"args":{"type":"array","items":{"type":"string"}},"check":{"type":"string","description":"Named foreground check from .agentor/checks.json."},"check_worker":{"type":"string","description":"Submitted worker whose integration is checked."},"background":{"type":"boolean"},"pty":{"type":"boolean","description":"Defaults to false. Set true only when the command needs a terminal."}}
        }}),
        json!({"name":"shell","description":format!("Run builds, tests or other commands in the workspace. Prefer read/read_batch, glob, grep and symbols for project inspection. Omit shell to use {}. Use that shell's syntax. Avoid pagers, editors and input prompts (e.g. git --no-pager diff --cached --check). Use foreground for immediate dependencies. For independent work use background:true, continue other work and process_wait only when blocked. May require user approval.", default_shell_name()),"parameters":{
            "type":"object","required":["script"],"additionalProperties":false,
            "properties":{"shell":{"type":"string","description":"Optional absolute path to a supported shell executable."},"script":{"type":"string"},"check":{"type":"string","description":"Named foreground check from .agentor/checks.json."},"check_worker":{"type":"string","description":"Submitted worker whose integration is checked."},"background":{"type":"boolean"},"pty":{"type":"boolean","description":"Defaults to false. Set true only when the command needs a terminal."}}
        }}),
        process_definition(
            "process_status",
            "Get the state of a background command started in this session.",
        ),
        process_definition(
            "process_output",
            "Read the current terminal tail or captured stdout and stderr of a finished command.",
        ),
        json!({"name":"process_wait","description":"When blocked, wait once for the first completed dependency. Pass additional pending process IDs in also; returns the winning result and its id. Do not poll.","parameters":{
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
    pub check: Option<String>,
    pub check_worker: Option<String>,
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
    pub check: Option<String>,
    pub check_worker: Option<String>,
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
            "shell" => decode(args).map(Self::Shell),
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
