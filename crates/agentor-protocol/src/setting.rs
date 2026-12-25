//! Permanent settings an operator may keep for a project: the registry, what
//! a setting says now, what a change would do, and the receipt of a change.
//!
//! The registry is code. A client and a model can only name a key it holds;
//! neither can add one. The runtime derives the project from the session, so
//! no type here carries a project, a path or a workspace.

use serde::{Deserialize, Serialize};

use crate::{ModelSource, ProposalId, ProposalStatus, StaleReason};

/// The settings of the registry.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum SettingKey {
    /// The model of new conversations of the project.
    #[serde(rename = "conversation.default_model")]
    ConversationDefaultModel,
}

/// What a client and a model may know about a setting before using it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct SettingDescriptor {
    pub key: SettingKey,
    pub description: &'static str,
    pub value_type: &'static str,
    pub scopes: &'static [&'static str],
    pub operations: &'static [&'static str],
    /// How the allowed values are found.
    pub choices: &'static str,
    /// When a saved value starts to matter.
    pub activation: &'static str,
    /// Who decides.
    pub authorization: &'static str,
    pub reversible: bool,
}

impl SettingKey {
    pub const ALL: [Self; 1] = [Self::ConversationDefaultModel];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::ConversationDefaultModel => "conversation.default_model",
        }
    }

    pub fn descriptor(self) -> SettingDescriptor {
        match self {
            Self::ConversationDefaultModel => SettingDescriptor {
                key: self,
                description: "The model of new conversations of this project. Existing conversations keep theirs.",
                value_type: "ModelKey",
                scopes: &["project"],
                operations: &["get", "set", "reset"],
                choices: "compatible_models_same_connection",
                activation: "new_conversation",
                authorization: "operator_confirmation",
                reversible: true,
            },
        }
    }
}

/// What is asked of a setting.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "operation", rename_all = "snake_case", deny_unknown_fields)]
pub enum SettingRequest {
    Set {
        value: String,
    },
    /// Removes the project's own value; it does not write the inherited one.
    Reset {},
    /// The inverse of the latest change, while nothing has changed since.
    Revert {
        change_id: String,
    },
}

/// What the next new conversation would run on, and why.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SettingForecast {
    /// `None` when nothing names a model and the client would have to ask.
    pub effective: Option<String>,
    pub source: ModelSource,
    /// What outranks the project's own value, if it has one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shadowed_by: Option<ModelSource>,
}

/// The present state of a setting.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SettingState {
    pub key: SettingKey,
    /// The project's own value. Its absence is not the same as a value equal
    /// to the inherited one.
    pub stored: Option<String>,
    /// Grows with every change, a reset included.
    pub revision: u64,
    #[serde(flatten)]
    pub forecast: SettingForecast,
    /// Whether the stored value can be used now. A new conversation is not
    /// silently moved to another model when it cannot.
    pub available: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_change: Option<SettingChanged>,
}

/// What a change would do. Computing it writes nothing.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SettingPreview {
    pub key: SettingKey,
    pub before: Option<String>,
    pub after: Option<String>,
    /// The revision the change was computed against.
    pub revision: u64,
    /// The next new conversation after the change.
    #[serde(flatten)]
    pub forecast: SettingForecast,
    /// The change this one takes back.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reverts: Option<String>,
}

impl SettingPreview {
    pub fn changes(&self) -> bool {
        self.before != self.after
    }
}

/// The receipt of a saved change. Repeating the operation returns the same one.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SettingChanged {
    pub change_id: String,
    pub before: Option<String>,
    pub after: Option<String>,
    pub revision: u64,
    pub at_ms: i64,
    /// Whether the model proposed the change; the operator confirmed it anyway.
    pub proposed_by_model: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reverts: Option<String>,
}

/// A change the session's model proposed, and every later reading of it.
/// `Pending → Rejected | Expired | Stale | Applied`; `Applied` means the value
/// was saved, not that a running conversation changed its model.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SettingProposal {
    pub proposal_id: ProposalId,
    pub status: ProposalStatus,
    pub preview: SettingPreview,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<StaleReason>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_in_seconds: Option<u64>,
}

/// A refusal of a setting operation. Nothing was written.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SettingError {
    /// Another proposal waits for the operator.
    Busy,
    /// The same tool call was repeated with different data.
    Conflict,
    /// The value or the proposal is hidden or absent; the two are not
    /// distinguished.
    NotFound,
    /// The operation is disabled or this session has no handler for it.
    Unavailable,
    /// The setting changed after it was read; the later decision is kept.
    Changed,
    /// The change is not the latest one, or was never made.
    NotRevertible,
    /// The value to restore cannot be used now.
    ValueUnavailable(String),
    /// The environment could not be read or written.
    Storage(String),
}

impl std::fmt::Display for SettingError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Busy => {
                formatter.write_str("busy: another setting change waits for the operator")
            }
            Self::Conflict => {
                formatter.write_str("conflict: this call already proposed a different change")
            }
            Self::NotFound => formatter
                .write_str("not_found: no such model on this connection, or no such proposal"),
            Self::Unavailable => {
                formatter.write_str("unavailable: settings cannot be changed from this session")
            }
            Self::Changed => {
                formatter.write_str("changed: the setting changed meanwhile; read it again")
            }
            Self::NotRevertible => formatter.write_str(
                "not_revertible: only the latest change can be undone, while nothing followed it",
            ),
            Self::ValueUnavailable(value) => {
                write!(formatter, "value_unavailable: {value} cannot be used now")
            }
            Self::Storage(reason) => write!(formatter, "storage: {reason}"),
        }
    }
}

impl std::error::Error for SettingError {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_registered_key_reads_back_by_its_name() {
        for key in SettingKey::ALL {
            let name = serde_json::to_value(key).unwrap();
            assert_eq!(name, key.as_str());
            assert_eq!(serde_json::from_value::<SettingKey>(name).unwrap(), key);
            assert_eq!(key.descriptor().key, key);
        }
        assert!(serde_json::from_str::<SettingKey>("\"provider.api_key\"").is_err());
    }
}
