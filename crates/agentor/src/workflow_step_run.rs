use std::{error::Error, path::Path};

use agentor_runtime::CancellationToken;
use agentor_runtime::workflow_control;
pub(crate) use agentor_runtime::workflow_control::WorkflowStepRunError;

use crate::{cli::WorkflowStepSource, snapshot_output_workspace};

pub(crate) async fn run(
    source: WorkflowStepSource,
    config: &Path,
    id: &str,
    cancellation: &CancellationToken,
) -> Result<String, Box<dyn Error>> {
    match source {
        WorkflowStepSource::Definition(path) => {
            Ok(workflow_control::run(&path, config, id, cancellation).await?)
        }
        WorkflowStepSource::Snapshot { path, save_next } => {
            let destination = save_next
                .as_deref()
                .map(|output| {
                    snapshot_output_workspace(output, "--save-next")
                        .map(|workspace| (workspace, output))
                })
                .transpose()?;
            let destination = destination
                .as_ref()
                .map(|(workspace, output)| (workspace, *output));
            Ok(
                workflow_control::run_snapshot(&path, config, id, destination, cancellation)
                    .await?,
            )
        }
    }
}
