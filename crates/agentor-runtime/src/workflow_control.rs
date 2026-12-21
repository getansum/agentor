//! Workflow step execution, profile resolution, and graph checkpoints.

use std::{borrow::Cow, num::NonZeroU32, path::Path};

use agentor_config::{AgentProfile, Config, ConfigError};
use agentor_core::RequestBudgetError;
use agentor_model::{CancellationToken, GenerationOptions};
use agentor_tools::{MutationError, Workspace};
use agentor_workflows::{
    ReadyStep, RunError, RunTransition, StepId, StepOutcome, StepSpec, StepStatus,
};
use futures_util::future::join_all;
use serde::Serialize;
use thiserror::Error;

use crate::{
    instructions,
    journal::{
        ExternalActionAttempt, ExternalActionError, ExternalActionStatus, ExternalActions, Journal,
    },
    provider_setup::{self, ProviderSetupError},
    text_generation::{self, TextGenerationError, TextRequest},
    workflow::snapshot::{SnapshotError, load_for_update},
    workflow_check::{WorkflowCheckError, load_workflow},
};

mod extensions;
mod inspection;
pub mod profiles;

/// Loads a validated workflow and returns its step IDs in dependency order.
pub fn order(path: &Path) -> Result<Vec<StepId>, WorkflowCheckError> {
    Ok(load_workflow(path)?.topological_order().cloned().collect())
}

const MAX_INPUT_BYTES: usize = 16 * 1024;
const MAX_RESPONSE_BYTES: usize = 8 * 1024;
const MAX_OUTPUT_TOKENS: NonZeroU32 = NonZeroU32::new(1024).unwrap();
const MAX_PARALLEL_STEPS: usize = 4;
const DEPENDENCY_INSTRUCTIONS: &str =
    include_str!("../prompts/tasks/workflow_dependencies.md").trim_ascii_end();

/// A validation, provider setup or single-request failure. Diagnostics never include
/// the contents of model inputs, responses or credentials.
#[derive(Debug, Error)]
pub enum WorkflowStepRunError {
    #[error(transparent)]
    Journal(#[from] ExternalActionError),
    #[error("step ID must be nonempty and contain no whitespace or control characters")]
    InvalidId,
    #[error(transparent)]
    Workflow(#[from] WorkflowCheckError),
    #[error(transparent)]
    Snapshot(#[from] SnapshotError),
    #[error("step ID not found in snapshot (IDs are case-sensitive)")]
    UnknownSnapshotStep,
    #[error("workflow step is not ready in snapshot")]
    NotReady,
    #[error("workflow snapshot has a running step with an unknown outcome")]
    InterruptedSnapshot,
    #[error(transparent)]
    Destination(#[from] MutationError),
    #[error("step ID not found in workflow (IDs are case-sensitive)")]
    NotFound,
    #[error("only steps without dependencies can be run independently")]
    HasDependencies,
    #[error("could not load workflow step configuration: {0}")]
    Config(#[from] ConfigError),
    #[error("step's named agent profile not found in configuration (names are case-sensitive)")]
    MissingProfile,
    #[error("workflow profile uses current; configure defaults.model or a single model")]
    ModelRequired,
    #[error("workflow step instructions and prompt exceed {MAX_INPUT_BYTES} bytes combined")]
    InputTooLarge,
    #[error("could not encode workflow step input")]
    InputEncoding,
    #[error("workflow step does not fit in the model's configured context window")]
    ContextWindow,
    #[error("could not estimate workflow step request size")]
    ContextEncoding,
    #[error(transparent)]
    ProviderSetup(#[from] ProviderSetupError),
    #[error("workflow step request cancelled")]
    Cancelled,
    #[error("a step declares read_only_tools; run the graph with read-only tools enabled")]
    ReadOnlyToolsRequired,
    #[error("workflow step requested a tool outside its read-only catalog")]
    InspectionToolDenied,
    #[error("workflow inspection turn failed")]
    InspectionFailed,
    #[error("workflow extension requires a graph run and explicit permission")]
    ExtensionDenied,
    #[error("invalid workflow MCP configuration, arguments or disabled tool")]
    InvalidMcp,
    #[error(
        "workflow MCP call failed or returned an invalid result; check external effects before retrying"
    )]
    McpFailed,
    #[error(
        "workflow MCP intent already exists; inspect effects and resume from the published checkpoint"
    )]
    McpAlreadyAttempted,
    #[error(transparent)]
    Generation(TextGenerationError),
}

/// Loads the two explicitly named files and runs one dependency-free step with
/// its configured profile. The caller must obtain confirmation before invoking
/// this function. Only the model request is timed; it uses no history or tools.
/// Returns the completed text, without printing or recording it. Cancelling or
/// dropping this future cancels the in-flight provider request.
pub async fn run(
    workflow_path: &Path,
    config_path: &Path,
    id: &str,
    cancellation: &CancellationToken,
) -> Result<String, WorkflowStepRunError> {
    if cancellation.is_cancelled() {
        return Err(WorkflowStepRunError::Cancelled);
    }
    let id = StepId::new(id).map_err(|_| WorkflowStepRunError::InvalidId)?;
    let workflow = load_workflow(workflow_path)?;
    let step = workflow.step(&id).ok_or(WorkflowStepRunError::NotFound)?;
    if !step.depends_on.is_empty() {
        return Err(WorkflowStepRunError::HasDependencies);
    }

    run_step(step, &[], config_path, cancellation).await
}

/// Runs one ready step from a validated snapshot after caller confirmation.
/// An optional workspace destination is checked before making a request and
/// published create-only on success. Cancellation before publication leaves no
/// journal entry; synchronous publication itself cannot be interrupted.
pub async fn run_snapshot(
    path: &Path,
    config_path: &Path,
    id: &str,
    destination: Option<(&Workspace, &Path)>,
    cancellation: &CancellationToken,
) -> Result<String, WorkflowStepRunError> {
    if cancellation.is_cancelled() {
        return Err(WorkflowStepRunError::Cancelled);
    }
    let id = StepId::new(id).map_err(|_| WorkflowStepRunError::InvalidId)?;
    let snapshot = load_for_update(path)?;
    let ready = snapshot
        .run()
        .ready_step(&id)
        .map_err(|error| match error {
            RunError::UnknownStep(_) => WorkflowStepRunError::UnknownSnapshotStep,
            _ => WorkflowStepRunError::NotReady,
        })?;
    if let Some((workspace, output)) = destination {
        workspace.check_create_path(output)?;
    }
    let text = run_ready(ready, config_path, cancellation).await?;
    if cancellation.is_cancelled() {
        return Err(WorkflowStepRunError::Cancelled);
    }
    if let Some((workspace, output)) = destination {
        snapshot.save_success(workspace, output, &id, text.clone())?;
    }
    Ok(text)
}

/// Summary of a published workflow run. Failed steps block their dependants.
pub struct WorkflowRunSummary {
    pub succeeded: usize,
    pub failed: usize,
    pub blocked: usize,
}

/// Optional ownership for a workflow run recorded in the session operation journal.
pub struct WorkflowRunJournal<'a> {
    pub database: &'a Path,
    pub session_id: &'a str,
}

/// A caller-approved MCP configuration and an independent trust database.
pub struct WorkflowMcp<'a> {
    pub config: &'a Path,
    pub trust_database: &'a Path,
}

/// Opt-ins for a graph run. A step can inspect the workspace only when both
/// `read_only_tools` here and the step's `read_only_tools` declaration are set.
#[derive(Default)]
pub struct WorkflowGraphOptions<'a> {
    pub checkpoints: bool,
    pub read_only_tools: bool,
    /// Permit explicit tool-free helper profiles in this snapshot.
    pub delegate: bool,
    /// Caller confirmed the static MCP calls and this exact executable configuration.
    pub mcp: Option<WorkflowMcp<'a>>,
    pub journal: Option<WorkflowRunJournal<'a>>,
}

/// Records a standalone graph run in the same journal read by `session actions`.
/// Dropping this future leaves an unknown outcome and does not resume the run.
pub async fn run_graph_journaled(
    source: &Path,
    config_path: &Path,
    workspace: &Workspace,
    output: &Path,
    checkpoints: bool,
    journal: WorkflowRunJournal<'_>,
    cancellation: &CancellationToken,
) -> Result<WorkflowRunSummary, Box<dyn std::error::Error>> {
    run_graph_with_options(
        source,
        config_path,
        workspace,
        output,
        WorkflowGraphOptions {
            checkpoints,
            journal: Some(journal),
            ..Default::default()
        },
        cancellation,
    )
    .await
}

/// Runs a graph from a validated snapshot with optional batch checkpoints and
/// journal ownership. Caller confirms provider calls, the destination, and any
/// inspection capability. Unpublished tool-enabled steps may be repeated from
/// the last checkpoint because their declaration explicitly permits replay.
pub async fn run_graph_with_options(
    source: &Path,
    config_path: &Path,
    workspace: &Workspace,
    output: &Path,
    options: WorkflowGraphOptions<'_>,
    cancellation: &CancellationToken,
) -> Result<WorkflowRunSummary, Box<dyn std::error::Error>> {
    let Some(journal) = &options.journal else {
        return Ok(run_graph_inner(
            source,
            config_path,
            workspace,
            output,
            &options,
            None,
            cancellation,
        )
        .await?);
    };
    if cancellation.is_cancelled() {
        return Err(WorkflowStepRunError::Cancelled.into());
    }
    workspace.check_create_path(output)?;
    let root = crate::WorkspaceRoot::new(workspace.root())?;
    let journal = Journal::open(journal.database.to_owned(), journal.session_id, root)?;
    let mut scope = journal.operation_scope();
    let attempt = scope.begin_workflow()?;
    let result = run_graph_inner(
        source,
        config_path,
        workspace,
        output,
        &options,
        Some(&scope),
        cancellation,
    )
    .await;
    let status = match &result {
        Ok(summary) if summary.failed == 0 => ExternalActionStatus::Completed,
        Err(WorkflowStepRunError::Cancelled) => ExternalActionStatus::Cancelled,
        _ => ExternalActionStatus::Failed,
    };
    attempt.finish_turn(status);
    Ok(result?)
}

/// Runs remaining ready steps in bounded batches and publishes a create-only snapshot.
/// Caller confirms provider calls and the output path. Existing running steps are never retried.
/// The original snapshot remains untouched. Cancellation discards unpublished transitions.
pub async fn run_graph(
    source: &Path,
    config_path: &Path,
    workspace: &Workspace,
    output: &Path,
    cancellation: &CancellationToken,
) -> Result<WorkflowRunSummary, WorkflowStepRunError> {
    run_graph_inner(
        source,
        config_path,
        workspace,
        output,
        &WorkflowGraphOptions::default(),
        None,
        cancellation,
    )
    .await
}

/// Like [`run_graph`], but publishes an immutable checkpoint after each batch,
/// before sending any requests for the next batch. A checkpoint can be passed
/// as `source` to a new run with a fresh output name. The current, unpublished
/// batch may need to be requested again after an interruption.
pub async fn run_graph_checkpointed(
    source: &Path,
    config_path: &Path,
    workspace: &Workspace,
    output: &Path,
    cancellation: &CancellationToken,
) -> Result<WorkflowRunSummary, WorkflowStepRunError> {
    run_graph_inner(
        source,
        config_path,
        workspace,
        output,
        &WorkflowGraphOptions {
            checkpoints: true,
            ..Default::default()
        },
        None,
        cancellation,
    )
    .await
}

async fn run_graph_inner(
    source: &Path,
    config_path: &Path,
    workspace: &Workspace,
    output: &Path,
    options: &WorkflowGraphOptions<'_>,
    journal: Option<&ExternalActions>,
    cancellation: &CancellationToken,
) -> Result<WorkflowRunSummary, WorkflowStepRunError> {
    let check_cancelled = || {
        if cancellation.is_cancelled() {
            Err(WorkflowStepRunError::Cancelled)
        } else {
            Ok(())
        }
    };
    check_cancelled()?;
    let mut snapshot = load_for_update(source)?;
    workspace.check_create_path(output)?;
    let config = Config::load(config_path)?;
    let mut extensions = extensions::GraphActions::default();
    for step in &snapshot.run().workflow().spec().steps {
        match snapshot.run().status(&step.id) {
            Some(StepStatus::Running) => return Err(WorkflowStepRunError::InterruptedSnapshot),
            Some(StepStatus::Pending | StepStatus::Ready)
                if step.read_only_tools && !options.read_only_tools =>
            {
                return Err(WorkflowStepRunError::ReadOnlyToolsRequired);
            }
            Some(StepStatus::Pending | StepStatus::Ready)
                if config.agent_profile(&step.agent).is_none() =>
            {
                return Err(WorkflowStepRunError::MissingProfile);
            }
            Some(StepStatus::Pending | StepStatus::Ready) => {
                extensions.validate(step, options, workspace, &config)?
            }
            _ => {}
        }
    }

    let config = workflow_catalog(config, cancellation).await?;
    let mut batch_number = 0;
    let mut unpublished: Vec<(ExternalActionAttempt, ExternalActionStatus)> = Vec::new();
    while !snapshot.run().is_finished() {
        check_cancelled()?;
        batch_number += 1;
        let checkpoint = options.checkpoints.then(|| {
            let mut name = output.as_os_str().to_os_string();
            name.push(format!(".batch-{batch_number}.json"));
            std::path::PathBuf::from(name)
        });
        if let Some(path) = &checkpoint {
            workspace.check_create_path(path)?;
        }
        let steps = snapshot
            .run()
            .ready_steps()
            .take(MAX_PARALLEL_STEPS)
            .collect::<Vec<_>>();
        if steps.is_empty() {
            return Err(WorkflowStepRunError::NotReady);
        }
        let ready = steps
            .into_iter()
            .map(|step| snapshot.run().ready_step(&step.id))
            .collect::<Result<Vec<_>, _>>()
            .map_err(|_| WorkflowStepRunError::NotReady)?;
        let config = &config;
        let intents = ready
            .into_iter()
            .map(|ready| {
                let attempt = journal
                    .map(|scope| {
                        scope.begin_workflow_step(ready.step.id.as_str(), &ready.step.agent)
                    })
                    .transpose()?;
                Ok((ready, attempt))
            })
            .collect::<Result<Vec<_>, ExternalActionError>>()?;
        let actions = &extensions;
        let batch = join_all(intents.into_iter().map(|(ready, attempt)| async move {
            let result = actions
                .run(
                    ready.step,
                    &ready.dependency_results,
                    config,
                    workspace,
                    cancellation,
                )
                .await;
            (ready.step.id.clone(), result, attempt)
        }))
        .await;
        check_cancelled()?;
        for (step, result, attempt) in batch {
            if let Some(attempt) = attempt {
                let status = if result.is_ok() {
                    ExternalActionStatus::Completed
                } else {
                    ExternalActionStatus::Failed
                };
                unpublished.push((attempt, status));
            }
            let outcome = match result {
                Ok(text) => StepOutcome::Succeeded(text),
                Err(WorkflowStepRunError::Cancelled) => {
                    return Err(WorkflowStepRunError::Cancelled);
                }
                Err(error) => StepOutcome::Failed {
                    reason: error.to_string(),
                    partial: None,
                },
            };
            snapshot.record(RunTransition::Start { step: step.clone() })?;
            snapshot.record(RunTransition::Finish { step, outcome })?;
        }
        if let Some(path) = &checkpoint {
            check_cancelled()?;
            snapshot.publish(workspace, path)?;
            for (attempt, status) in unpublished.drain(..) {
                attempt.finish_turn(status);
            }
            agentor_diagnostics::info!(event = "workflow_batch_checkpointed", batch = batch_number, path = %path.display());
        } else {
            snapshot.check_size()?;
        }
    }

    let run = snapshot.run();
    let mut summary = WorkflowRunSummary {
        succeeded: 0,
        failed: 0,
        blocked: 0,
    };
    for step in &run.workflow().spec().steps {
        match run.status(&step.id) {
            Some(StepStatus::Finished(StepOutcome::Succeeded(_))) => summary.succeeded += 1,
            Some(StepStatus::Finished(StepOutcome::Failed { .. })) => summary.failed += 1,
            Some(StepStatus::Blocked { .. }) => summary.blocked += 1,
            _ => return Err(WorkflowStepRunError::NotReady),
        }
    }
    check_cancelled()?;
    snapshot.publish(workspace, output)?;
    for (attempt, status) in unpublished {
        attempt.finish_turn(status);
    }
    Ok(summary)
}

async fn run_ready(
    ready: ReadyStep<'_, String>,
    config_path: &Path,
    cancellation: &CancellationToken,
) -> Result<String, WorkflowStepRunError> {
    run_step(
        ready.step,
        &ready.dependency_results,
        config_path,
        cancellation,
    )
    .await
}

async fn workflow_catalog(
    config: Config,
    cancellation: &CancellationToken,
) -> Result<Config, WorkflowStepRunError> {
    tokio::select! {
        biased;
        () = cancellation.cancelled() => Err(WorkflowStepRunError::Cancelled),
        config = crate::model_catalog::workflow(config) => Ok(config),
    }
}

async fn run_step(
    step: &StepSpec,
    dependency_results: &[(&StepId, &String)],
    config_path: &Path,
    cancellation: &CancellationToken,
) -> Result<String, WorkflowStepRunError> {
    if cancellation.is_cancelled() {
        return Err(WorkflowStepRunError::Cancelled);
    }
    if step.delegate.is_some() || step.mcp.is_some() {
        return Err(WorkflowStepRunError::ExtensionDenied);
    }
    if step.read_only_tools {
        return Err(WorkflowStepRunError::ReadOnlyToolsRequired);
    }
    let config = Config::load(config_path)?;
    if config.agent_profile(&step.agent).is_none() {
        return Err(WorkflowStepRunError::MissingProfile);
    }
    let config = workflow_catalog(config, cancellation).await?;
    run_configured(step, dependency_results, &config, None, cancellation).await
}

async fn run_configured(
    step: &StepSpec,
    dependency_results: &[(&StepId, &String)],
    config: &Config,
    inspection_workspace: Option<&Workspace>,
    cancellation: &CancellationToken,
) -> Result<String, WorkflowStepRunError> {
    let profile = config
        .agent_profile(&step.agent)
        .ok_or(WorkflowStepRunError::MissingProfile)?;
    let model = workflow_model(config, profile).ok_or(WorkflowStepRunError::ModelRequired)?;
    let request = build_request(config, profile, step, dependency_results)?;
    if let Some(workspace) = inspection_workspace {
        if cancellation.is_cancelled() {
            return Err(WorkflowStepRunError::Cancelled);
        }
        let provider = provider_setup::connect(config, model)?;
        return inspection::run(
            provider.as_ref(),
            request,
            model.context_window,
            workspace,
            cancellation,
        )
        .await;
    }
    let mut request = request.prepare();
    request
        .validate_context(model.context_window)
        .map_err(|error| match error {
            RequestBudgetError::Encoding => WorkflowStepRunError::ContextEncoding,
            RequestBudgetError::Budget(_) => WorkflowStepRunError::ContextWindow,
        })?;
    if cancellation.is_cancelled() {
        return Err(WorkflowStepRunError::Cancelled);
    }

    let provider = provider_setup::connect(config, model)?;
    let result = text_generation::generate_prepared(provider.as_ref(), request, cancellation).await;
    result.map_err(|error| match error {
        TextGenerationError::Cancelled => WorkflowStepRunError::Cancelled,
        error => WorkflowStepRunError::Generation(error),
    })
}

#[derive(Serialize)]
struct StepInput<'a> {
    prompt: &'a str,
    dependency_results: Vec<DependencyResult<'a>>,
}

#[derive(Serialize)]
struct DependencyResult<'a> {
    id: &'a StepId,
    result: &'a str,
}

fn workflow_model<'a>(
    config: &'a Config,
    profile: &'a AgentProfile,
) -> Option<&'a agentor_config::ModelConfig> {
    profile
        .model()
        .or_else(|| config.default_or_single_model().map(|(model, _)| model))
}

fn build_request(
    config: &Config,
    profile: &AgentProfile,
    step: &StepSpec,
    dependency_results: &[(&StepId, &String)],
) -> Result<TextRequest, WorkflowStepRunError> {
    let model = workflow_model(config, profile).ok_or(WorkflowStepRunError::ModelRequired)?;
    let mut instructions = instructions::workflow(config, model, profile.instructions());
    let prompt = if dependency_results.is_empty() {
        Cow::Borrowed(step.prompt.as_str())
    } else {
        instructions.push_str("\n\n");
        instructions.push_str(DEPENDENCY_INSTRUCTIONS);
        let input = StepInput {
            prompt: &step.prompt,
            dependency_results: dependency_results
                .iter()
                .map(|&(id, result)| DependencyResult { id, result })
                .collect(),
        };
        Cow::Owned(serde_json::to_string(&input).map_err(|_| WorkflowStepRunError::InputEncoding)?)
    };
    if instructions.len().saturating_add(prompt.len()) > MAX_INPUT_BYTES {
        return Err(WorkflowStepRunError::InputTooLarge);
    }

    let max_output_tokens = model
        .max_output_tokens
        .unwrap_or(MAX_OUTPUT_TOKENS)
        .min(MAX_OUTPUT_TOKENS);
    Ok(TextRequest {
        model: model.id.clone(),
        instructions: Some(instructions),
        prompt: prompt.into_owned(),
        generation: GenerationOptions {
            max_output_tokens: Some(max_output_tokens.get()),
            ..GenerationOptions::default()
        },
        max_response_bytes: MAX_RESPONSE_BYTES,
    })
}

#[cfg(test)]
mod tests;
