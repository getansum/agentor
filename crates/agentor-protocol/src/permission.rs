use std::{ffi::OsString, path::PathBuf};

use crate::{CommandId, SessionInstanceId};

/// Opaque identity of one pending request, unique during this process.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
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
}
