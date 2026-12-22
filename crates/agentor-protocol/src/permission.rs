use serde::{Deserialize, Serialize};
use std::{ffi::OsString, path::PathBuf};

use crate::{CommandId, SessionInstanceId};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PathAccess {
    Read,
    Write,
}

impl std::fmt::Display for PathAccess {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Read => "read",
            Self::Write => "write",
        })
    }
}

/// A canonical target, optionally including its descendants.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PathScope {
    pub path: PathBuf,
    pub recursive: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PathRule {
    pub access: PathAccess,
    pub scope: PathScope,
    pub allow: bool,
}

/// Opaque identity of one pending request, unique during this process.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct PermissionRequestId(pub u64);

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PermissionOperation {
    McpInput {
        server: String,
        request: String,
    },
    McpSampling {
        server: String,
        request: String,
    },
    McpTool {
        server: String,
        tool: String,
        arguments_json: String,
    },
    /// One invocation's canonical filesystem targets outside its default scope.
    ExternalPaths {
        tool: String,
        paths: Vec<PathBuf>,
        access: PathAccess,
        /// Only these scopes may be remembered, narrowest first.
        scopes: Vec<PathScope>,
    },
    DeleteFile {
        directory: PathBuf,
        path: PathBuf,
    },
    LocalCommand {
        directory: PathBuf,
        program: PathBuf,
        args: Vec<OsString>,
        execution: CommandExecution,
    },
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CommandExecution {
    #[default]
    Foreground,
    Background,
    Terminal,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PermissionRequest {
    pub id: PermissionRequestId,
    pub operation: PermissionOperation,
    /// Present for a request made by a model turn.
    pub owner: Option<(SessionInstanceId, CommandId)>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PermissionResponse {
    Input(String),
    Approve,
    Deny,
    Remember { scope: PathScope, allow: bool },
}
