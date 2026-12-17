use std::{
    fmt, io,
    path::{Path, PathBuf},
};

pub use agentor_hooks::{Event, ProjectPath};
use agentor_hooks::{
    EventOrigin, HookAction, HookConfigError, HookId, HookRegistry, Observation,
    RestrictionDecision,
};
use thiserror::Error;

use crate::local_toml::{format_location, line_and_column, read_source};

#[derive(Default)]
pub struct HookSummary {
    pub before_write: usize,
    pub after_write: usize,
    pub task_finished: usize,
    pub deny_write: usize,
}

impl fmt::Display for HookSummary {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let total = self.before_write + self.after_write + self.task_finished;
        write!(
            f,
            "Hooks: {total}\nbefore-write: {} (deny: {})\nafter-write: {}\ntask-finished: {}",
            self.before_write, self.deny_write, self.after_write, self.task_finished
        )
    }
}

/// Matched hook IDs in registry order within each category.
#[derive(Debug, PartialEq, Eq)]
pub struct HookPreview {
    pub observers: Vec<HookId>,
    /// An empty list means the hooks raise no objection; it grants no permission.
    pub denials: Vec<HookId>,
}

impl fmt::Display for HookPreview {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Observers: {}", self.observers.len())?;
        for id in &self.observers {
            write!(f, "\n  {:?}", id.as_str())?;
        }
        write!(f, "\nDenials: {}", self.denials.len())?;
        for id in &self.denials {
            write!(f, "\n  {:?}", id.as_str())?;
        }
        Ok(())
    }
}

#[derive(Debug, Error)]
pub enum HooksCheckError {
    #[error("could not read hooks file {path:?}: {source}")]
    Read {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error("invalid hooks file {path:?}{}: {source}", format_location(*.location))]
    Config {
        path: PathBuf,
        location: Option<(usize, usize)>,
        #[source]
        source: HookConfigError,
    },
}

pub fn check(path: &Path) -> Result<HookSummary, HooksCheckError> {
    let registry = load_registry(path)?;
    let mut summary = HookSummary::default();
    for hook in registry.definitions() {
        match hook.action {
            HookAction::Observe(Observation::BeforeWrite(_)) => summary.before_write += 1,
            HookAction::Observe(Observation::AfterWrite(_)) => summary.after_write += 1,
            HookAction::Observe(Observation::TaskFinished) => summary.task_finished += 1,
            HookAction::DenyWrite { .. } => {
                summary.before_write += 1;
                summary.deny_write += 1;
            }
        }
    }
    Ok(summary)
}

/// Loads the explicit config and previews a top-level event. Write paths are
/// matched lexically by the registry, without accessing the target path.
pub fn preview(path: &Path, event: &Event) -> Result<HookPreview, HooksCheckError> {
    let registry = load_registry(path)?;
    let origin = EventOrigin::default();
    let evaluation = registry.evaluate(event, &origin);
    let observers = evaluation
        .observers
        .into_iter()
        .map(|observer| observer.definition().id.clone())
        .collect();
    let denials = match evaluation.decision {
        RestrictionDecision::NoObjection => Vec::new(),
        RestrictionDecision::Denied(restrictions) => restrictions
            .into_iter()
            .map(|restriction| restriction.definition.id.clone())
            .collect(),
    };
    Ok(HookPreview { observers, denials })
}

pub(crate) fn load_registry(path: &Path) -> Result<HookRegistry, HooksCheckError> {
    let input = read_source(path).map_err(|source| HooksCheckError::Read {
        path: path.into(),
        source,
    })?;
    HookRegistry::from_toml(&input).map_err(|source| {
        let location = match source {
            HookConfigError::Toml { byte_offset } => {
                byte_offset.map(|offset| line_and_column(&input, offset))
            }
            _ => None,
        };
        HooksCheckError::Config {
            path: path.into(),
            location,
            source,
        }
    })
}

#[cfg(test)]
#[path = "hooks_check_tests.rs"]
mod tests;
