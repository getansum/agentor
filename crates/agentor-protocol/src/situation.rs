//! What a session may learn about where it runs: the client, its role, the
//! model that answers and why, and the access it has. The runtime owns these
//! facts; the model and the clients only read this limited view.
//!
//! The view never carries a project name, a path, a branch, a title, a stable
//! identifier, instructions, messages or secrets.

use serde::{Deserialize, Serialize};

/// The kind of client that drives the session, not the address of a connection.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClientKind {
    Cli,
    Desktop,
    /// A one-shot run with no operator to answer questions.
    Headless,
    /// The embedding application did not identify itself.
    #[default]
    Unknown,
}

impl ClientKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Cli => "cli",
            Self::Desktop => "desktop",
            Self::Headless => "headless",
            Self::Unknown => "unknown",
        }
    }

    /// Whether an operator can confirm a proposal or change a setting by hand.
    pub fn is_interactive(self) -> bool {
        matches!(self, Self::Cli | Self::Desktop)
    }
}

/// Whether the session answers the operator or works for a coordinator.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionRole {
    Primary,
    Worker,
}

impl SessionRole {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Primary => "primary",
            Self::Worker => "worker",
        }
    }
}

/// The kind of environment the session belongs to.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionScope {
    Project,
}

/// The confirmed reason a model was selected. Never inferred from matching names.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelSource {
    /// The operator chose this model for the conversation.
    Explicit,
    /// A one-time choice for a single message.
    Once,
    /// The active profile names the model.
    Profile,
    /// Carried over from another conversation or from the previous turn.
    Inherited,
    /// The model the operator saved for new conversations of the project.
    Project,
    /// The configured default or the last model selected by hand.
    Default,
    /// The reason was not recorded, for example in a conversation saved earlier.
    #[default]
    Unknown,
}

impl ModelSource {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Explicit => "explicit",
            Self::Once => "once",
            Self::Profile => "profile",
            Self::Inherited => "inherited",
            Self::Project => "project",
            Self::Default => "default",
            Self::Unknown => "unknown",
        }
    }
}

/// How far the session may change the project. The mode does not promise that
/// a particular operation is allowed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AccessMode {
    ReadOnly,
    ReadWrite,
    Bypass,
}

impl AccessMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ReadOnly => "read_only",
            Self::ReadWrite => "read_write",
            Self::Bypass => "bypass",
        }
    }
}

/// The public key of the model that serves a request and why it was chosen.
/// The key is `provider/alias` from the configuration; it does not claim to
/// know the physical model behind a proxy.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelSelection {
    /// `None` when the configuration key of the running model is not known.
    pub key: Option<String>,
    pub source: ModelSource,
}

/// The facts a session cannot derive from its own policy: they are fixed when
/// the runtime prepares the session and replaced together with its model.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SessionOrigin {
    pub client: ClientKind,
    pub profile: Option<String>,
    pub model: ModelSelection,
    /// How much of environment control the trusted launch configuration enables.
    pub control: crate::ControlMode,
    /// Keys of the models of the running model's connection, from the local
    /// configuration: the only targets of a one-time choice.
    pub connection_models: Vec<String>,
}

/// The answer of `session_inspect`: the conditions of the request that
/// produced the call. Built from an allow-list of fields.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionProjection {
    pub version: u32,
    pub client: ClientKind,
    pub scope: SessionScope,
    pub role: SessionRole,
    pub profile: Option<String>,
    pub model: ModelSelection,
    /// Trust and access mode are separate facts.
    pub workspace_trusted: bool,
    pub access_mode: AccessMode,
    /// A pending one-time model choice. `None` means there is none, not that
    /// no model is selected.
    pub next_model: Option<String>,
}

impl SessionProjection {
    pub const VERSION: u32 = 1;
}
