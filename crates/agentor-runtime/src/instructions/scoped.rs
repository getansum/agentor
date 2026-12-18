use std::{
    collections::BTreeSet,
    io,
    path::{Path, PathBuf},
};

use agentor_core::Session;
use agentor_model::{Message, ToolCall};
use agentor_tools::Workspace;
use serde_json::Value;

#[cfg(test)]
mod tests;

pub(crate) fn attach_scoped(
    session: &mut Session,
    workspace: &Workspace,
    startup: &[(PathBuf, String)],
    startup_paths_are_workspace_relative: bool,
) {
    let workspace = workspace.clone();
    let startup_bytes = startup.iter().map(|(_, text)| text.len() as u64).sum();
    let startup_dirs: BTreeSet<_> = startup
        .iter()
        .filter(|_| startup_paths_are_workspace_relative)
        .filter_map(|(path, _)| path.parent().map(Path::to_path_buf))
        .collect();
    session.set_scoped_instructions(move |current| {
        // Pair only host-produced tool results with their original calls, including
        // the completed prefix restored from a question checkpoint.
        let mut directories = BTreeSet::new();
        let mut calls = [].iter();
        for message in current {
            match message {
                Message::Assistant(assistant) => calls = assistant.tool_calls.iter(),
                Message::Tool(result) => {
                    let Some(call) = calls.next().filter(|call| call.id == result.tool_call_id)
                    else {
                        continue;
                    };
                    if !matches!(call.name.as_str(), "read" | "read_batch" | "glob" | "grep") {
                        continue;
                    }
                    let Ok(data) = serde_json::from_str::<Value>(&result.content) else {
                        continue;
                    };
                    if data.get("error").is_some() {
                        continue;
                    }
                    if matches!(call.name.as_str(), "glob" | "grep") {
                        collect_search_scopes(&workspace, call, &data, &mut directories);
                    } else {
                        collect_read_scopes(&workspace, call, &data, &mut directories);
                    }
                }
                _ => (),
            }
        }
        let rules = agentor_config::read_project_instructions(
            workspace.root(),
            directories.difference(&startup_dirs),
            startup_bytes,
        )
        .map_err(io::Error::other)?;
        if rules.is_empty() {
            return Ok(String::new());
        }

        let blocks = rules
            .iter()
            .map(|(path, text)| super::Block {
                source: super::PromptSource::Project,
                name: path.to_string_lossy(),
                text,
            })
            .collect::<Vec<_>>();
        Ok(format!(
            "Apply each of these project instructions only within the directory containing its AGENTS.md and that directory's descendants. More specific instructions take precedence within their scope.\n\n{}",
            super::render(&blocks)
        ))
    });
}

fn collect_read_scopes(
    workspace: &Workspace,
    call: &ToolCall,
    data: &Value,
    directories: &mut BTreeSet<PathBuf>,
) {
    if call.name == "read" {
        if let Some(path) = call.arguments.get("path").and_then(Value::as_str) {
            collect_scope(workspace, path, data, directories);
        }
    } else if let Some((paths, results)) = call
        .arguments
        .get("paths")
        .and_then(Value::as_array)
        .zip(data.get("results").and_then(Value::as_array))
    {
        for (path, item) in paths.iter().zip(results) {
            if let Some(path) = path.as_str()
                && item.get("path").and_then(Value::as_str) == Some(path)
                && let Some(result) = item.get("result")
            {
                collect_scope(workspace, path, result, directories);
            }
        }
    }
}

fn collect_search_scopes(
    workspace: &Workspace,
    call: &ToolCall,
    data: &Value,
    directories: &mut BTreeSet<PathBuf>,
) {
    let field = if call.name == "glob" || data["paths"].is_array() {
        "paths"
    } else if data["counts"].is_array() {
        "counts"
    } else {
        "lines"
    };
    let Some(rows) = data.get(field).and_then(Value::as_array) else {
        return;
    };
    let directory = call.arguments.get("directory").and_then(Value::as_str);
    let Ok(scope) = workspace.resolve(Path::new(directory.unwrap_or_default())) else {
        return;
    };
    if !scope.is_dir() {
        return;
    }
    collect_directory_scope(workspace, &scope, directories);

    // Only paths exposed by the bounded tool result can introduce deeper scopes.
    let paths: BTreeSet<_> = rows
        .iter()
        .filter_map(|row| {
            let path = if field == "paths" {
                row
            } else {
                row.get("path")?
            };
            // Search displays paths lossily. An ambiguous display string must
            // not resolve to a different file whose rules were never in scope.
            path.as_str()
                .filter(|path| !path.contains(char::REPLACEMENT_CHARACTER))
        })
        .collect();
    for path in paths {
        if let Ok(file) = workspace.resolve_file(Path::new(path))
            && file.starts_with(&scope)
            && file == workspace.root().join(path)
            && let Some(parent) = file.parent()
        {
            collect_directory_scope(workspace, parent, directories);
        }
    }
}

fn collect_scope(
    workspace: &Workspace,
    path: &str,
    result: &Value,
    directories: &mut BTreeSet<PathBuf>,
) {
    let path = Path::new(path);
    let directory = if result.get("entries").is_some_and(Value::is_array) {
        workspace.resolve(path).ok().filter(|path| path.is_dir())
    } else if result.get("lines").is_some_and(Value::is_array)
        || result.get("snapshot_id").is_some()
    {
        workspace
            .resolve_file(path)
            .ok()
            .and_then(|path| path.parent().map(Path::to_path_buf))
    } else {
        None
    };
    if let Some(directory) = directory {
        collect_directory_scope(workspace, &directory, directories);
    }
}

fn collect_directory_scope(
    workspace: &Workspace,
    directory: &Path,
    directories: &mut BTreeSet<PathBuf>,
) {
    if let Ok(relative) = directory.strip_prefix(workspace.root()) {
        directories.extend(
            relative
                .ancestors()
                .filter(|dir| !dir.as_os_str().is_empty())
                .map(Path::to_path_buf),
        );
    }
}
