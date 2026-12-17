use std::{fmt, path::Path};

use agentor_runtime::workflow::StepId;
use agentor_runtime::workflow::snapshot::{
    self, SnapshotError, SnapshotStepState, SnapshotSummary as RuntimeSnapshotSummary,
};

pub(crate) use agentor_runtime::workflow::snapshot::initialize;

#[derive(Debug)]
pub(crate) struct SnapshotSummary(RuntimeSnapshotSummary);

impl fmt::Display for SnapshotSummary {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(f, "Steps: {}", self.0.step_count)?;
        writeln!(f, "Accepted transitions: {}", self.0.transition_count)?;
        write!(f, "Finished: {}", self.0.finished)
    }
}

pub(crate) fn inspect(path: &Path) -> Result<SnapshotSummary, SnapshotError> {
    snapshot::inspect(path).map(SnapshotSummary)
}

#[derive(Debug)]
pub(crate) struct SnapshotReady(Vec<StepId>);

impl fmt::Display for SnapshotReady {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Ready steps: ")?;
        f.debug_list()
            .entries(self.0.iter().map(StepId::as_str))
            .finish()
    }
}

pub(crate) fn ready(path: &Path) -> Result<SnapshotReady, SnapshotError> {
    snapshot::ready(path).map(SnapshotReady)
}

#[derive(Debug)]
pub(crate) struct SnapshotStepStatus {
    id: StepId,
    status: SnapshotStepState,
}

impl fmt::Display for SnapshotStepStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let status = match self.status {
            SnapshotStepState::Pending => "Waiting",
            SnapshotStepState::Ready => "Ready",
            SnapshotStepState::Running => "Running",
            SnapshotStepState::Succeeded => "Succeeded",
            SnapshotStepState::Failed => "Failed",
            SnapshotStepState::Blocked => "Blocked",
        };
        writeln!(f, "Step: {:?}", self.id.as_str())?;
        write!(f, "Status: {status}")
    }
}

pub(crate) fn step_status(path: &Path, id: &str) -> Result<SnapshotStepStatus, SnapshotError> {
    let id = StepId::new(id).map_err(|_| SnapshotError::InvalidStepId)?;
    let status = snapshot::step_status(path, &id)?;
    Ok(SnapshotStepStatus { id, status })
}

#[cfg(test)]
mod tests {
    use std::error::Error;

    use agentor_runtime::Workspace;
    use agentor_runtime::workflow::Workflow;

    use super::*;

    #[test]
    fn snapshot_commands_preserve_their_text_output() -> Result<(), Box<dyn Error>> {
        let directory = tempfile::tempdir()?;
        let workspace = Workspace::new(directory.path())?;
        let workflow = Workflow::from_toml(
            r#"
[workflow]
name = "manual"
[[steps]]
id = "review"
agent = "reviewer"
prompt = "Review"
depends_on = ["build"]
[[steps]]
id = "build"
agent = "developer"
prompt = "Build"
"#,
        )?;
        let filename = Path::new("run.json");
        initialize(&workspace, filename, &workflow)?;
        let path = directory.path().join(filename);
        assert_eq!(
            inspect(&path)?.to_string(),
            "Steps: 2\nAccepted transitions: 0\nFinished: false"
        );
        assert_eq!(ready(&path)?.to_string(), r#"Ready steps: ["build"]"#);
        assert_eq!(
            step_status(&path, "review")?.to_string(),
            "Step: \"review\"\nStatus: Waiting"
        );
        Ok(())
    }

    #[test]
    fn step_status_validates_the_id_before_reading_without_echoing_it() {
        for id in ["", " build", "private\nvalue", "private\0value"] {
            let error = step_status(Path::new("unused.json"), id).unwrap_err();
            assert!(matches!(error, SnapshotError::InvalidStepId));
            assert_eq!(
                error.to_string(),
                "step ID must be nonempty and contain no whitespace or control characters"
            );
            assert_eq!(format!("{error:?}"), "InvalidStepId");
            assert!(error.source().is_none());
        }
    }
}
