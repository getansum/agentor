use std::{fmt, path::Path};

use agentor_runtime::workflow_control::profiles::{
    self, ResolvedStepProfile, WorkflowProfilesError,
};

#[derive(Debug)]
pub(crate) struct WorkflowProfilesSummary(Vec<ResolvedStepProfile>);

impl fmt::Display for WorkflowProfilesSummary {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Step profiles: {}", self.0.len())?;
        for step in &self.0 {
            write!(
                f,
                "\n{:?}\t{:?}\t{:?}",
                step.step_id.as_str(),
                step.profile,
                step.model_id
            )?;
        }
        Ok(())
    }
}

pub(crate) fn validate(
    workflow: &Path,
    config: &Path,
) -> Result<WorkflowProfilesSummary, WorkflowProfilesError> {
    profiles::validate(workflow, config).map(WorkflowProfilesSummary)
}

#[cfg(test)]
#[path = "workflow_profiles_tests.rs"]
mod tests;
