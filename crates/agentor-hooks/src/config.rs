use serde::Deserialize;
use thiserror::Error;

use crate::{
    HookAction, HookDefinition, HookId, HookRegistry, Observation, ProjectPath, WriteScope,
};

#[derive(Debug, Error)]
pub enum HookConfigError {
    #[error("invalid hooks TOML")]
    Toml { byte_offset: Option<usize> },
    #[error("invalid ID in hook entry {entry}")]
    InvalidId { entry: usize },
    #[error("invalid relative path in hook entry {entry}")]
    InvalidPath { entry: usize },
    #[error("empty denial reason in hook entry {entry}")]
    EmptyReason { entry: usize },
    #[error("duplicate hook ID")]
    DuplicateId,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Config {
    hooks: Vec<Definition>,
}

#[derive(Deserialize)]
#[serde(tag = "event", rename_all = "kebab-case", deny_unknown_fields)]
enum Definition {
    BeforeWrite {
        id: String,
        #[serde(default)]
        priority: i32,
        under: Option<String>,
        deny: Option<String>,
    },
    AfterWrite {
        id: String,
        #[serde(default)]
        priority: i32,
        under: Option<String>,
    },
    TaskFinished {
        id: String,
        #[serde(default)]
        priority: i32,
    },
}

impl HookRegistry {
    /// Parses explicit declarative hook definitions, without performing any actions.
    pub fn from_toml(source: &str) -> Result<Self, HookConfigError> {
        let config: Config =
            toml::from_str(source).map_err(|error: toml::de::Error| HookConfigError::Toml {
                byte_offset: error.span().map(|span| span.start),
            })?;
        let definitions = config
            .hooks
            .into_iter()
            .enumerate()
            .map(|(index, definition)| definition.validate(index + 1))
            .collect::<Result<Vec<_>, _>>()?;
        Self::new(definitions).map_err(|_| HookConfigError::DuplicateId)
    }
}

impl Definition {
    fn validate(self, entry: usize) -> Result<HookDefinition, HookConfigError> {
        let scope = |under: Option<String>| match under {
            Some(path) if !path.contains('\0') => ProjectPath::new(path)
                .map(WriteScope::Under)
                .map_err(|_| HookConfigError::InvalidPath { entry }),
            Some(_) => Err(HookConfigError::InvalidPath { entry }),
            None => Ok(WriteScope::Any),
        };
        let (id, priority, action) = match self {
            Self::BeforeWrite {
                id,
                priority,
                under,
                deny,
            } => {
                let scope = scope(under)?;
                let action = match deny {
                    Some(reason) if reason.trim().is_empty() => {
                        return Err(HookConfigError::EmptyReason { entry });
                    }
                    Some(reason) => HookAction::DenyWrite { scope, reason },
                    None => HookAction::Observe(Observation::BeforeWrite(scope)),
                };
                (id, priority, action)
            }
            Self::AfterWrite {
                id,
                priority,
                under,
            } => (
                id,
                priority,
                HookAction::Observe(Observation::AfterWrite(scope(under)?)),
            ),
            Self::TaskFinished { id, priority } => {
                (id, priority, HookAction::Observe(Observation::TaskFinished))
            }
        };
        let id = HookId::new(id).map_err(|_| HookConfigError::InvalidId { entry })?;
        Ok(HookDefinition {
            id,
            priority,
            action,
        })
    }
}
