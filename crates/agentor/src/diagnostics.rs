//! Starts the recorder and reads or clears its reports. Never record report access.
use agentor_diagnostics::{self as diagnostics, Guard};
use std::{ffi::OsString, io};

/// Recording never decides whether the client runs.
pub(crate) fn start() -> Option<Guard> {
    diagnostics::directory()
        .and_then(|dir| diagnostics::start(&dir))
        .inspect_err(|error| eprintln!("Could not start diagnostics: {error}"))
        .ok()
}

const USAGE: &str =
    "Usage: agentor diagnostics show [--include-content] | agentor diagnostics clear
Show the latest report, or delete every report kept on this device.
--include-content prints prompts, files, tool output and possibly secrets. Do not share this output.";

pub(crate) fn command(args: &[OsString]) -> io::Result<()> {
    let include_content = match args {
        [help] | [_, help] if help == "--help" || help == "-h" => {
            println!("{USAGE}");
            return Ok(());
        }
        [action] if action == "clear" => return diagnostics::clear(&diagnostics::directory()?),
        [action] if action == "show" => false,
        [action, flag] if action == "show" && flag == "--include-content" => true,
        _ => return Err(io::Error::new(io::ErrorKind::InvalidInput, USAGE)),
    };
    if include_content {
        eprintln!("Warning: This output may contain secrets. Do not share it.");
    }
    let report = diagnostics::report(&diagnostics::directory()?, include_content)?;
    serde_json::to_writer_pretty(io::stdout().lock(), &report)?;
    println!();
    Ok(())
}
