//! `agentor default-model`: shows and resets the project's model for new
//! conversations without a model, a provider or a valid configuration.

use std::{
    error::Error,
    io::{self, Write},
    path::Path,
};

use agentor_runtime::{
    ClientKind,
    application::EnvironmentRoot,
    settings::{reset_default_model, saved_default_model},
};

/// How many saved changes are shown.
const HISTORY: usize = 10;

pub(crate) fn run(
    environment: &EnvironmentRoot,
    directory: &Path,
    reset: bool,
) -> Result<(), Box<dyn Error>> {
    let mut output = io::stdout().lock();
    if reset {
        match reset_default_model(environment, directory, ClientKind::Cli)? {
            Some(change) => writeln!(
                output,
                "New conversations of this project no longer use {}.",
                name(change.before.as_deref())
            )?,
            None => writeln!(output, "This project has no default model.")?,
        }
        return Ok(());
    }
    let saved = saved_default_model(environment, directory, HISTORY)?;
    match &saved.model {
        Some(model) => writeln!(
            output,
            "New conversations of this project use {}.",
            name(Some(model))
        )?,
        None => writeln!(output, "This project has no default model.")?,
    }
    for change in &saved.changes {
        writeln!(
            output,
            "  #{}  {} → {}{}",
            change.revision,
            name(change.before.as_deref()),
            name(change.after.as_deref()),
            match (&change.reverts, change.proposed_by_model) {
                (Some(_), _) => "  (undo)",
                (None, true) => "  (offered by the model)",
                (None, false) => "",
            }
        )?;
    }
    Ok(())
}

/// Saved names are configuration text: control characters stay visible.
fn name(value: Option<&str>) -> String {
    value.map_or_else(|| "none".into(), |value| value.escape_debug().to_string())
}
