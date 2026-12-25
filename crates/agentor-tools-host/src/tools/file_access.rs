//! Authorizes explicitly selected filesystem targets for one tool invocation.

use std::{collections::BTreeSet, error::Error, io, path::Path};

use agentor_model::ToolCall;
use agentor_protocol::PathAccess;
use agentor_tools::{Workspace, builtin::Tool};
use serde_json::Value;

use super::Dispatcher;

impl Dispatcher {
    pub fn inspection_needs_dispatch(&self, call: &ToolCall) -> bool {
        let Some(paths) = arguments(call, Tool::from_name(&call.name)) else {
            return false;
        };
        let workspace = self.workspace.for_file_tools().with_path_wildcards();
        paths.into_iter().any(|path| {
            workspace
                .file_tool_path(path)
                .is_ok_and(|target| !workspace.allows_file_tool_path(&target))
        })
    }

    pub(super) async fn file_workspace(
        &mut self,
        call: &ToolCall,
        tool: Option<Tool>,
    ) -> Result<Workspace, Box<dyn Error>> {
        let Some(paths) = arguments(call, tool) else {
            return Ok(self.workspace.clone());
        };
        let access = match tool {
            Some(
                Tool::Write
                | Tool::Edit
                | Tool::Mkdir
                | Tool::Delete
                | Tool::Move
                | Tool::WebDownload
                | Tool::ApplyPatch,
            ) => PathAccess::Write,
            _ => PathAccess::Read,
        };
        let mut workspace = self.workspace.for_file_tools();
        if access == PathAccess::Write
            && let Some(private) = agentor_executor::permissions::ProjectRules::private_directory()
        {
            workspace = workspace.with_path_filter(move |path| !path.starts_with(&private));
        }
        if access == PathAccess::Read {
            workspace = workspace.with_path_wildcards();
        }
        let external = paths
            .iter()
            .map(|path| workspace.file_tool_path(path))
            .collect::<io::Result<BTreeSet<_>>>()?
            .into_iter()
            .filter(|path| !workspace.allows_file_tool_path(path))
            .collect::<Vec<_>>();
        if external.is_empty() {
            return Ok(workspace);
        }
        let permissions = self.permissions.as_ref().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::PermissionDenied,
                "this host cannot approve filesystem access outside the workspace",
            )
        })?;
        let workspace = workspace.with_approved_paths(external.clone());
        let store =
            agentor_executor::permissions::PermissionRequests::for_project(workspace.root())?;
        let rules = permissions
            .confirm_external_paths(
                &store,
                call.name.clone(),
                access,
                external,
                &self.cancellation,
            )
            .await?;
        Ok(workspace.with_path_filter(move |path| rules.permits_entry(path)))
    }
}

// Only typed file tools get the extended workspace. Keep this in sync with
// their schemas; the tools still validate all arguments and resolve paths at use.
fn arguments(call: &ToolCall, tool: Option<Tool>) -> Option<Vec<&Path>> {
    let args = &call.arguments;
    let one = |key| args.get(key).and_then(Value::as_str).map(Path::new);
    let array = |key| {
        args.get(key)
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
    };
    Some(match tool {
        None if call.name == "view_image" => one("path").into_iter().collect(),
        Some(Tool::Read | Tool::Write | Tool::Edit | Tool::Mkdir | Tool::Delete) => {
            one("path").into_iter().collect()
        }
        Some(Tool::Move) => [one("path"), one("destination")]
            .into_iter()
            .flatten()
            .collect(),
        Some(Tool::Glob | Tool::Grep) => one("path")
            .or_else(|| one("directory"))
            .into_iter()
            .collect(),
        Some(Tool::WebDownload) => one("path").into_iter().collect(),
        Some(Tool::ReadBatch) => array("paths")
            .filter_map(Value::as_str)
            .map(Path::new)
            .collect(),
        Some(Tool::ApplyPatch) => array("files")
            .filter_map(|file| file.get("path").and_then(Value::as_str))
            .map(Path::new)
            .collect(),
        _ => return None,
    })
}
