//! Display and select project sessions before the interactive runtime starts.

use std::{
    error::Error,
    io::{self, IsTerminal, Write},
    path::Path,
};

use agentor_runtime::{interactive::LaunchSession, project_data};
use serde::Serialize;

#[derive(Serialize)]
struct Row {
    id: i64,
    name: String,
    selected: bool,
    last_active: Option<i64>,
}

fn project(directory: &Path) -> Result<(String, Vec<Row>), Box<dyn Error>> {
    let (root, entries) = project_data::sessions(directory)?;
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

pub(crate) fn list(directory: &Path, json: bool) -> Result<(), Box<dyn Error>> {
    let (root, rows) = project(directory)?;
    let mut output = io::stdout().lock();
    if json {
        serde_json::to_writer(&mut output, &rows)?;
        writeln!(output)?;
    } else {
        table(&mut output, &root, &rows)?;
    }
    Ok(())
}

pub(crate) fn pick(directory: &Path) -> Result<Option<LaunchSession>, Box<dyn Error>> {
    let (root, rows) = project(directory)?;
    if rows.is_empty() {
        return Err("No saved sessions. Run 'agentor new'.".into());
    }
    if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
        return Err("Choose a session with 'agentor resume <ID>' or 'agentor resume --last'. Run 'agentor sessions' to list IDs.".into());
    }
    let mut output = io::stdout();
    table(&mut output, &root, &rows)?;
    loop {
        write!(output, "Session ID (Enter to cancel) > ")?;
        output.flush()?;
        let mut input = String::new();
        io::stdin().read_line(&mut input)?;
        let input = input.trim();
        if input.is_empty() {
            return Ok(None);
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
