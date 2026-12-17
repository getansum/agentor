use std::{fmt, path::Path};

use agentor_runtime::{
    workflow::{StepId, WorkflowCheckError},
    workflow_control,
};

/// The step IDs of a validated workflow in dependency order.
#[derive(Debug)]
pub(crate) struct WorkflowOrder(Vec<StepId>);

impl fmt::Display for WorkflowOrder {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Step order: ")?;
        f.debug_list()
            .entries(self.0.iter().map(StepId::as_str))
            .finish()
    }
}

/// Loads and validates the local workflow and returns its ordered step IDs.
pub(crate) fn inspect(path: &Path) -> Result<WorkflowOrder, WorkflowCheckError> {
    workflow_control::order(path).map(WorkflowOrder)
}
