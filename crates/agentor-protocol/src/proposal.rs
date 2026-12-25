//! A one-time model choice the session's model proposes and only the operator
//! decides. The runtime owns the proposal; the model reads its status and the
//! client resolves it. Nothing here grants a right: a proposal names a model
//! of the same connection, and the text of a model, a file or a tool result
//! is never a decision.

use serde::{Deserialize, Serialize};

/// How much of environment control a launch enables. Read only from the
/// trusted launch configuration, never from the project or the model.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ControlMode {
    /// The baseline request: no status of the session environment and no
    /// control schemas; a direct call of a known schema is rejected.
    Off,
    /// The model learns the conditions of its session and may read them.
    #[default]
    Inspect,
    /// Also: the model may propose a model for one message.
    Once,
    /// Also: the model may propose a change of a project setting.
    Settings,
}

impl ControlMode {
    pub fn informs(self) -> bool {
        self != Self::Off
    }

    pub fn proposes(self) -> bool {
        matches!(self, Self::Once | Self::Settings)
    }

    /// Whether the model may propose a permanent change.
    pub fn settles(self) -> bool {
        self == Self::Settings
    }
}

/// Names one proposal inside the session instance that created it. It is not
/// a secret and gives no right to decide.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ProposalId(pub String);

/// `Pending → Rejected | Expired | Stale | Accepted`, then
/// `Accepted → Applied | Cancelled | Stale | Failed`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProposalStatus {
    /// Waits for the operator.
    Pending,
    Rejected,
    /// The operator did not decide in time.
    Expired,
    /// The conditions it was made under no longer hold; see the reason.
    Stale,
    /// Waits for the next suitable message of the operator.
    Accepted,
    /// Bound to the execution of one message. Not a promise of an answer.
    Applied,
    /// The operator withdrew an accepted choice before it was used.
    Cancelled,
    /// The message could not be prepared for the proposed model.
    Failed,
}

impl ProposalStatus {
    /// Whether the proposal still occupies the session's single slot.
    pub fn is_open(self) -> bool {
        matches!(self, Self::Pending | Self::Accepted)
    }
}

/// Why a proposal went stale, safe to show to the model.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StaleReason {
    /// An accepted choice was not used in time.
    Expired,
    /// The client, the profile, the model or the access changed.
    ConditionsChanged,
    /// The operator sent a message before deciding.
    NewMessage,
    /// The operator selected a model by hand.
    ModelChanged,
    /// The project setting was changed after the proposal was made.
    SettingChanged,
}

/// The operator's wording, shared by every client and by the refusal of a
/// message.
impl std::fmt::Display for StaleReason {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::Expired => "it expired",
            Self::ConditionsChanged => "the session's conditions changed",
            Self::NewMessage => "another message came first",
            Self::ModelChanged => "another model was selected",
            Self::SettingChanged => "the project setting changed",
        })
    }
}

/// The receipt of a proposal and every later reading of it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelProposal {
    pub proposal_id: ProposalId,
    pub status: ProposalStatus,
    /// The model that answered when the proposal was made.
    pub from: String,
    /// The model proposed for one message.
    pub to: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<StaleReason>,
    /// Whole seconds left while the proposal is open. The runtime sets the
    /// lifetime; nobody extends it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_in_seconds: Option<u64>,
}

/// The operator's answer to a pending proposal.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProposalDecision {
    Accept,
    Reject,
}

/// One model the session may propose: a key of the current connection.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NextModelOption {
    pub key: String,
    /// The alias inside the connection.
    pub label: String,
    /// Whether this model answers now.
    pub current: bool,
}

/// A refusal of a proposal operation. A refusal is never reported to the
/// model as success.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProposalError {
    /// Another proposal is open, a one-time choice is in use, or a message is
    /// already waiting. Repeat only on the operator's explicit request.
    Busy,
    /// The same tool call was repeated with different data.
    Conflict,
    /// The target is hidden or absent; the two are not distinguished.
    NotFound,
    /// The operation is disabled or this session has no handler for it.
    Unavailable,
    /// No operator can give a trusted decision here.
    InteractionRequired,
}

impl std::fmt::Display for ProposalError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::Busy => {
                "busy: another model choice is open or in use, or a message is already waiting"
            }
            Self::Conflict => "conflict: this call already proposed a different model",
            Self::NotFound => "not_found: no such model or proposal in this session",
            Self::Unavailable => {
                "unavailable: one-time model choice is not available in this session"
            }
            Self::InteractionRequired => {
                "interaction_required: no operator can decide in this session"
            }
        })
    }
}

impl std::error::Error for ProposalError {}
