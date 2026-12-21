use std::{fmt, path::Path};

use agentor_config::Config;
pub use agentor_config::ConfigError;
use agentor_workflows::StepId;
use thiserror::Error;

use crate::workflow_check::{WorkflowCheckError, load_workflow};

/// A workflow step's resolved profile and model.
#[derive(Debug)]
pub struct ResolvedStepProfile {
    pub step_id: StepId,
    pub profile: String,
    pub model_id: String,
}

/// A workflow step whose exact profile name is absent from the configuration.
#[derive(Debug)]
pub struct MissingStepProfile {
    pub step_id: StepId,
    pub profile: String,
}

impl fmt::Display for MissingStepProfile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "step {:?} needs profile {:?}",
            self.step_id.as_str(),
            self.profile
        )
    }
}

/// A workflow or configuration load failure, or unresolved profile references.
#[derive(Debug, Error)]
pub enum WorkflowProfilesError {
    #[error(transparent)]
    Workflow(#[from] WorkflowCheckError),
    // ConfigError's Display can include unescaped paths and TOML keys.
    #[error("could not load workflow profile configuration: {:?}", .0.to_string())]
    Config(#[from] ConfigError),
    #[error(
        "missing workflow agent profiles: {}",
        .0.iter().map(ToString::to_string).collect::<Vec<_>>().join(", ")
    )]
    MissingProfiles(Vec<MissingStepProfile>),
    #[error("workflow profile {0:?} uses current; configure defaults.model or a single model")]
    ModelRequired(String),
}

/// Loads the explicit workflow and config, then checks every step's exact profile
/// name. If any profile is missing, returns all missing references in declaration
/// order instead of a partial summary. This function performs no output or execution.
pub fn validate(
    workflow_path: &Path,
    config_path: &Path,
) -> Result<Vec<ResolvedStepProfile>, WorkflowProfilesError> {
    let workflow = load_workflow(workflow_path)?;
    let config = Config::load(config_path)?;
    let mut resolved = Vec::new();
    let mut missing = Vec::new();

    for step in &workflow.spec().steps {
        if let Some(profile) = &step.delegate
            && config.agent_profile(profile).is_none()
        {
            missing.push(MissingStepProfile {
                step_id: step.id.clone(),
                profile: profile.clone(),
            });
        }
        match config.agent_profile(&step.agent) {
            Some(profile) => resolved.push(ResolvedStepProfile {
                step_id: step.id.clone(),
                profile: step.agent.clone(),
                model_id: super::workflow_model(&config, profile)
                    .ok_or_else(|| WorkflowProfilesError::ModelRequired(step.agent.clone()))?
                    .id
                    .clone(),
            }),
            None => missing.push(MissingStepProfile {
                step_id: step.id.clone(),
                profile: step.agent.clone(),
            }),
        }
    }

    if !missing.is_empty() {
        return Err(WorkflowProfilesError::MissingProfiles(missing));
    }
    Ok(resolved)
}
