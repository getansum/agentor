//! Process-local CLI options and read/clear commands. Never record report access.
use agentor_diagnostics::preference;
use std::{
    ffi::OsString,
    io::{self, IsTerminal, Write},
};

use agentor_diagnostics::{self as diagnostics, Guard, Mode};

pub(crate) fn options(args: &[OsString]) -> io::Result<(Option<Mode>, &[OsString])> {
    if let [flag, rest @ ..] = args
        && let Some(value) = flag.to_str().and_then(|s| s.strip_prefix("--diagnostics="))
    {
        return Ok((Some(Mode::parse(value)?), rest));
    }
    Ok((None, args))
}

pub(crate) fn choose(flag: Option<Mode>, interactive: bool) -> io::Result<Mode> {
    let prompt = interactive && io::stdin().is_terminal() && io::stdout().is_terminal();
    if let Some(mode) = preference::resolve(flag, prompt)? {
        return Ok(mode);
    }
    let Some(mode) = ask(&mut io::stdin().lock(), &mut io::stdout().lock())? else {
        return Ok(Mode::Standard);
    };
    preference::save(mode)?;
    Ok(mode)
}

#[test]
fn first_launch_requires_a_choice_for_full() -> io::Result<()> {
    for (text, expected) in [
        ("", None),
        ("\n", Some(Mode::Standard)),
        ("2\n", Some(Mode::Off)),
        ("invalid\nfull\n", Some(Mode::Full)),
    ] {
        let mut output = Vec::new();
        assert_eq!(ask(&mut text.as_bytes(), &mut output)?, expected);
        assert!(String::from_utf8_lossy(&output).contains("secrets"));
    }
    Ok(())
}

fn ask(input: &mut impl io::BufRead, out: &mut impl Write) -> io::Result<Option<Mode>> {
    writeln!(
        out,
        "Local diagnostics · all projects, CLI and Desktop\n1. Standard — events and timing only\n2. Off — no recording\n3. Full — include content. {}",
        preference::WARNING
    )?;
    loop {
        write!(out, "Save a mode [1/2/3, Enter for Standard]: ")?;
        out.flush()?;
        let mut line = String::new();
        if input.read_line(&mut line)? == 0 {
            return Ok(None);
        }
        return Ok(Some(match line.trim() {
            "" | "1" | "standard" => Mode::Standard,
            "2" | "off" => Mode::Off,
            "3" | "full" => Mode::Full,
            _ => continue,
        }));
    }
}

pub(crate) fn start(mode: Mode) -> Option<Guard> {
    match mode {
        Mode::Off => return None,
        Mode::Full => eprintln!(
            "Warning: Full diagnostics may store prompts, files, and secrets locally for this run."
        ),
        Mode::Standard => {}
    }
    diagnostics::directory()
        .and_then(|dir| diagnostics::start(&dir, mode))
        .inspect_err(|error| eprintln!("Could not start diagnostics: {error}"))
        .ok()
}

const USAGE: &str =
    "Usage: agentor diagnostics show [--include-content] | agentor diagnostics clear
       agentor diagnostics status | agentor diagnostics set off|standard|full
Show or clear reports, or manage the saved mode for future CLI and Desktop launches.
Full may store prompts, files, tool output and secrets locally.
--include-content prints sensitive local data from a Full run. Do not share this output.";

pub(crate) fn command(args: &[OsString]) -> io::Result<()> {
    let include_content = match args {
        [help] | [_, help] if help == "--help" || help == "-h" => {
            println!("{USAGE}");
            return Ok(());
        }
        [action] if action == "status" => {
            println!(
                "Saved diagnostics mode: {}",
                preference::saved()?.map_or("unset", Mode::name)
            );
            return Ok(());
        }
        [action, value] if action == "set" => {
            let mode = Mode::parse(value.to_str().unwrap_or_default())?;
            if mode == Mode::Full {
                eprintln!("Warning: {}", preference::WARNING);
            }
            preference::save(mode)?;
            println!(
                "Saved diagnostics mode: {} (next CLI and Desktop launches)",
                mode.name()
            );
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
