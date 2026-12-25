//! Display and select project sessions before the interactive runtime starts.

use std::{
    error::Error,
    io::{self, IsTerminal, Write},
    path::Path,
};

use agentor_runtime::{application::EnvironmentRoot, interactive::LaunchSession, project_data};
use serde::Serialize;

#[derive(Serialize)]
struct Row {
    id: i64,
    name: String,
    selected: bool,
    last_active: Option<i64>,
}

fn project(
    environment: &EnvironmentRoot,
    directory: &Path,
) -> Result<(String, Vec<Row>), Box<dyn Error>> {
    let (root, entries) = project_data::sessions(environment, directory)?;
    let mut rows = entries
        .into_iter()
        .map(|entry| Row {
            id: entry.number,
            name: entry.title,
            selected: entry.active,
            last_active: entry.last_active,
        })
        .collect::<Vec<_>>();
    rows.sort_by_key(|row| std::cmp::Reverse((row.selected, row.last_active, row.id)));
    let root = root.as_path().display().to_string();
    #[cfg(windows)]
    let root = if let Some(unc) = root.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{unc}")
    } else {
        root.strip_prefix(r"\\?\").unwrap_or(&root).to_owned()
    };
    Ok((root, rows))
}

pub(crate) fn list(
    environment: &EnvironmentRoot,
    directory: &Path,
    json: bool,
) -> Result<(), Box<dyn Error>> {
    let (root, rows) = project(environment, directory)?;
    let mut output = io::stdout().lock();
    if json {
        serde_json::to_writer(&mut output, &rows)?;
        writeln!(output)?;
    } else {
        table(&mut output, &root, &rows)?;
    }
    Ok(())
}

pub(crate) fn pick(
    environment: &EnvironmentRoot,
    directory: &Path,
    default_launch: bool,
) -> Result<Option<LaunchSession>, Box<dyn Error>> {
    let terminal = io::stdin().is_terminal() && io::stdout().is_terminal();
    if default_launch && !terminal {
        return Ok(Some(LaunchSession::Default));
    }
    let (root, rows) = project(environment, directory)?;
    if !default_launch && rows.is_empty() {
        return Err("No saved sessions. Run 'agentor new'.".into());
    }
    if !terminal {
        return Err("Choose a session with 'agentor resume <ID>' or 'agentor resume --last'. Run 'agentor sessions' to list IDs.".into());
    }
    Ok(choose(
        &root,
        &rows,
        default_launch,
        io::stdin().lock(),
        io::stdout(),
    )?)
}

fn choose(
    root: &str,
    rows: &[Row],
    default_launch: bool,
    mut reader: impl io::BufRead,
    mut output: impl Write,
) -> io::Result<Option<LaunchSession>> {
    if default_launch {
        match rows {
            [] => return Ok(Some(LaunchSession::Default)),
            [only] => return Ok(Some(LaunchSession::Resume(only.id))),
            _ => (),
        }
    }
    table(&mut output, root, rows)?;
    loop {
        if default_launch {
            write!(output, "Session ID or n for new (Enter to cancel) > ")?;
        } else {
            write!(output, "Session ID (Enter to cancel) > ")?;
        }
        output.flush()?;
        let mut input = String::new();
        reader.read_line(&mut input)?;
        let input = input.trim();
        if input.is_empty() {
            return Ok(None);
        }
        if default_launch && (input.eq_ignore_ascii_case("n") || input.eq_ignore_ascii_case("new"))
        {
            return Ok(Some(LaunchSession::New(String::new())));
        }
        if let Ok(id) = crate::cli::session_number(input)
            && rows.iter().any(|row| row.id == id)
        {
            return Ok(Some(LaunchSession::Resume(id)));
        }
        writeln!(output, "Choose a session ID from the list.")?;
    }
}

fn table(output: &mut impl Write, root: &str, rows: &[Row]) -> io::Result<()> {
    writeln!(output, "Sessions · {}\n", root.escape_debug())?;
    if rows.is_empty() {
        return writeln!(output, "No saved sessions. Run 'agentor new'.");
    }
    writeln!(output, "    {:>4}  {:<28}  LAST ACTIVE (UTC)", "ID", "NAME")?;
    for row in rows {
        let marker = if row.selected { '›' } else { ' ' };
        let escaped = row.name.escape_debug().to_string();
        let mut chars = escaped.chars();
        let mut name: String = chars.by_ref().take(27).collect();
        if chars.next().is_some() {
            name.push('…');
        }
        let timestamp = row
            .last_active
            .and_then(|seconds| jiff::Timestamp::from_second(seconds).ok())
            .map_or_else(
                || "—".to_owned(),
                |time| time.strftime("%Y-%m-%d %H:%M").to_string(),
            );
        writeln!(output, "  {marker} {:>4}  {name:<28}  {timestamp}", row.id)?;
    }
    writeln!(output, "\nOpen: agentor resume <ID>    New: agentor new")
}

#[test]
fn default_launch_only_prompts_for_multiple_sessions() -> io::Result<()> {
    let rows = [7, 42].map(|id| Row {
        id,
        name: format!("Chat {id}"),
        selected: id == 7,
        last_active: None,
    });
    let mut output = Vec::new();
    assert_eq!(
        choose(".", &[], true, &b""[..], &mut output)?,
        Some(LaunchSession::Default)
    );
    assert_eq!(
        choose(".", &rows[..1], true, &b""[..], &mut output)?,
        Some(LaunchSession::Resume(7))
    );
    assert!(output.is_empty());
    for (input, expected) in [
        ("99\n42\n", Some(LaunchSession::Resume(42))),
        ("n\n", Some(LaunchSession::New(String::new()))),
        ("\n", None),
        ("", None),
    ] {
        output.clear();
        assert_eq!(
            choose(".", &rows, true, input.as_bytes(), &mut output)?,
            expected
        );
        let prompt = String::from_utf8_lossy(&output);
        assert!(
            prompt.contains("Chat 7") && prompt.contains("Chat 42") && prompt.contains("n for new")
        );
    }
    Ok(())
}
