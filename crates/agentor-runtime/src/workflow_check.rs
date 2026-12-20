use std::{
    fmt, io,
    path::{Path, PathBuf},
};

use agentor_workflows::{InvalidStepId, StepId, Workflow, WorkflowError, WorkflowRun};
use thiserror::Error;

use crate::local_toml::{format_location, line_and_column, read_source};

/// A validated workflow's name, step count and initially ready IDs in declaration order.
#[derive(Debug, PartialEq, Eq)]
pub struct WorkflowSummary {
    name: String,
    step_count: usize,
    ready: Vec<StepId>,
}

impl WorkflowSummary {
    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn step_count(&self) -> usize {
        self.step_count
    }

    pub fn ready(&self) -> &[StepId] {
        &self.ready
    }
}

impl fmt::Display for WorkflowSummary {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(f, "Workflow: {:?}", self.name)?;
        writeln!(f, "Steps: {}", self.step_count)?;
        write!(f, "Initially ready: ")?;
        f.debug_list()
            .entries(self.ready.iter().map(StepId::as_str))
            .finish()
    }
}

/// A file read, TOML or graph validation error for the requested path.
#[derive(Debug, Error)]
pub enum WorkflowCheckError {
    #[error("could not read workflow file {path:?}: {source}")]
    Read {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error("invalid workflow TOML in {path:?}{}: expected [workflow] metadata and step definitions", format_location(*.location))]
    InvalidToml {
        path: PathBuf,
        location: Option<(usize, usize)>,
    },
    #[error("invalid workflow graph in {path:?}: {reason}")]
    InvalidGraph { path: PathBuf, reason: &'static str },
}

/// A validated step's ID and direct dependencies in `depends_on` order.
#[derive(Debug, PartialEq, Eq)]
pub struct WorkflowStepSummary {
    id: StepId,
    depends_on: Vec<StepId>,
}

impl WorkflowStepSummary {
    pub fn id(&self) -> &StepId {
        &self.id
    }

    pub fn depends_on(&self) -> &[StepId] {
        &self.depends_on
    }
}

impl fmt::Display for WorkflowStepSummary {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(f, "Step: {:?}", self.id.as_str())?;
        write!(f, "Direct dependencies: ")?;
        f.debug_list()
            .entries(self.depends_on.iter().map(StepId::as_str))
            .finish()
    }
}

/// A step ID, workflow read or validation, or exact lookup error.
#[derive(Debug, Error)]
pub enum WorkflowStepError {
    #[error(transparent)]
    InvalidId(#[from] InvalidStepId),
    #[error(transparent)]
    Check(#[from] WorkflowCheckError),
    #[error("step {id:?} not found in workflow file {path:?}", id = .id.as_str())]
    NotFound { path: PathBuf, id: StepId },
}

/// Validates the ID, loads the workflow with the same limits as [`check`], and looks up
/// the exact, case-sensitive ID. The result contains no prompt or execution state.
pub fn inspect_step(path: &Path, id: &str) -> Result<WorkflowStepSummary, WorkflowStepError> {
    let id = StepId::new(id)?;
    let workflow = load_workflow(path)?;
    let Some(step) = workflow.step(&id) else {
        return Err(WorkflowStepError::NotFound {
            path: path.to_owned(),
            id,
        });
    };
    Ok(WorkflowStepSummary {
        id,
        depends_on: step.depends_on.clone(),
    })
}

/// Reads one local UTF-8 file and validates its workflow without executing any step.
/// The input may contain at most 1 MiB; the reader can consume one extra byte to detect overflow.
/// Only regular files are accepted, including through symlinks to regular files.
/// The path is checked before opening and the opened handle is checked before reading.
/// These checks are not atomic: a path replaced during opening can still cause `open`
/// to block or have device-specific effects. Some virtual files report themselves as
/// regular files. The byte limit does not bound I/O time or guarantee a consistent
/// snapshot if the file changes during the read.
pub fn check(path: &Path) -> Result<WorkflowSummary, WorkflowCheckError> {
    let workflow = load_workflow(path)?;
    let spec = workflow.spec();
    Ok(WorkflowSummary {
        name: spec.workflow.name.clone(),
        step_count: spec.steps.len(),
        ready: WorkflowRun::<()>::new(&workflow)
            .ready_steps()
            .map(|step| step.id.clone())
            .collect(),
    })
}

pub fn load_workflow(path: &Path) -> Result<Workflow, WorkflowCheckError> {
    agentor_diagnostics::info!(event = "workflow_load_started", path = %path.display());
    let source = read_source(path)
        .map_err(|source| WorkflowCheckError::Read {
            path: path.to_owned(),
            source,
        })
        .inspect_err(
            |error| agentor_diagnostics::warn!(event = "workflow_load_failed", error = %error),
        )?;
    Workflow::from_toml(&source).map_err(|error| {
        // Parser diagnostics may contain source excerpts; graph errors may contain IDs.
        let reason = match error {
            WorkflowError::Toml(error) => {
                return WorkflowCheckError::InvalidToml {
                    path: path.to_owned(),
                    location: error
                        .span()
                        .map(|span| line_and_column(&source, span.start)),
                };
            }
            WorkflowError::DuplicateStep(_) => "duplicate step ID",
            WorkflowError::UnknownDependency { .. } => "dependency on an unknown step",
            WorkflowError::DuplicateDependency { .. } => "duplicate dependency",
            WorkflowError::Cycle { .. } => "dependency cycle prevents ordering steps",
        };
        WorkflowCheckError::InvalidGraph {
            path: path.to_owned(),
            reason,
        }
    }).inspect(|workflow| agentor_diagnostics::info!(event = "workflow_loaded", path = %path.display(), steps = workflow.spec().steps.len()))
      .inspect_err(|error| agentor_diagnostics::warn!(event = "workflow_load_failed", error = %error))
}

#[cfg(test)]
mod step_tests;

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;
    use crate::local_toml::MAX_BYTES as MAX_WORKFLOW_BYTES;

    #[test]
    fn summarizes_only_initially_ready_ids_in_declaration_order()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("my feature.toml");
        fs::write(
            &path,
            r#"
[workflow]
name = "feature"
[[steps]]
id = "second"
agent = "developer"
prompt = "private prompt"
[[steps]]
id = "finish"
agent = "developer"
depends_on = ["second", "first"]
prompt = "private prompt"
[[steps]]
id = "first"
agent = "developer"
prompt = "private prompt"
"#,
        )?;
        assert_eq!(
            check(&path)?.to_string(),
            "Workflow: \"feature\"\nSteps: 3\nInitially ready: [\"second\", \"first\"]"
        );
        Ok(())
    }

    #[test]
    fn limits_actual_utf8_bytes() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("boundary.toml");
        let header = "steps = []\n[workflow]\nname = \"café\"\n#";
        let mut source = header.as_bytes().to_vec();
        source.resize(MAX_WORKFLOW_BYTES, b' ');
        fs::write(&path, &source)?;
        assert_eq!(check(&path)?.name, "café");

        source.push(b' ');
        fs::write(&path, &source)?;
        let Err(error @ WorkflowCheckError::Read { .. }) = check(&path) else {
            panic!("expected the file to exceed the byte limit");
        };
        assert!(error.to_string().contains("exceeds the 1 MiB limit"));
        Ok(())
    }

    #[test]
    fn rejects_directories() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let Err(error @ WorkflowCheckError::Read { .. }) = check(dir.path()) else {
            panic!("expected a directory to be rejected");
        };
        assert!(error.to_string().contains("must be a regular file"));
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn rejects_character_devices() {
        let path = Path::new("/dev/null");
        let Err(error @ WorkflowCheckError::Read { .. }) = check(path) else {
            panic!("expected a device to be rejected");
        };
        assert!(error.to_string().contains("must be a regular file"));
    }

    #[test]
    fn rejects_invalid_utf8_without_echoing_bytes() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("invalid-utf8.toml");
        fs::write(&path, b"private bytes\xff")?;
        let Err(error @ WorkflowCheckError::Read { .. }) = check(&path) else {
            panic!("expected invalid UTF-8 to be rejected");
        };
        let diagnostic = error.to_string();
        assert!(diagnostic.contains("not valid UTF-8"));
        assert!(!diagnostic.contains("private bytes"));
        Ok(())
    }

    #[test]
    fn graph_diagnostic_does_not_echo_step_ids() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("invalid-graph.toml");
        fs::write(
            &path,
            r#"
[workflow]
name = "feature"
[[steps]]
id = "private-step-id"
agent = "developer"
prompt = "private prompt"
depends_on = ["private-missing-id"]
"#,
        )?;
        let Err(error @ WorkflowCheckError::InvalidGraph { .. }) = check(&path) else {
            panic!("expected an unknown dependency error");
        };
        let diagnostic = error.to_string();
        assert!(diagnostic.contains("dependency on an unknown step"));
        assert!(!format!("{error:?}").contains("private-"));
        assert!(!diagnostic.contains("private-"));
        Ok(())
    }

    #[test]
    fn diagnostic_reports_location_without_source_excerpt() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("invalid.toml");
        fs::write(
            &path,
            "[workflow]\nname = \"feature\"\n[[steps]]\nid = \"do\"\nagent = \"developer\"\nprompt = \"private prompt\" trailing\n",
        )?;
        let Err(error @ WorkflowCheckError::InvalidToml { .. }) = check(&path) else {
            panic!("expected a TOML error");
        };
        let diagnostic = error.to_string();
        assert!(diagnostic.contains("invalid.toml"));
        assert!(diagnostic.contains("line 6, column"));
        assert!(!diagnostic.contains("private prompt"));
        Ok(())
    }
}
