//! One skill catalog per inference step for discovery, activation and resource reads.
use std::{
    collections::BTreeSet,
    error::Error,
    path::{Path, PathBuf},
};

use agentor_core::Session;
use agentor_model::Message;
use agentor_tools::{Workspace, skills::Catalog};
use serde_json::Value;

#[derive(Default)]
pub(super) struct Skills {
    home: Option<PathBuf>,
    directory: Option<PathBuf>,
    visible: Option<Catalog>,
    discovered: BTreeSet<PathBuf>,
    manual: Option<(String, String)>,
}

impl Skills {
    pub(super) fn with_home(home: Option<PathBuf>) -> Self {
        Self {
            home,
            ..Self::default()
        }
    }

    pub(super) fn set_directory(&mut self, directory: Option<PathBuf>) {
        self.directory = directory;
    }

    fn catalog(&self, workspace: &Workspace, paths: &[PathBuf]) -> Catalog {
        let root = workspace.root();
        let directory = self.directory.as_deref().unwrap_or(root);
        let project = agentor_config::project_root(root).unwrap_or(root);
        let scopes = paths
            .iter()
            .chain(&self.discovered)
            .filter_map(|path| {
                if path.is_dir() {
                    Some(path.as_path())
                } else {
                    path.parent()
                }
            })
            .take(64)
            .map(Path::to_owned)
            .collect::<Vec<_>>();
        Catalog::discover_scoped(project, directory, self.home.as_deref(), &scopes)
            .with_paths(paths)
    }

    pub(super) fn refresh(&mut self, workspace: &Workspace, session: &mut Session) {
        let current = session.active_turn_messages();
        let paths = observed_paths(workspace, current);
        for path in &paths {
            if self.discovered.len() == 64 {
                break;
            }
            self.discovered.insert(path.clone());
        }
        // A skill found through a path stays listed: the list is part of the
        // instructions, and changing it makes the provider re-read the conversation.
        let paths: Vec<_> = self.discovered.iter().cloned().chain(paths).collect();
        let catalog = self.catalog(workspace, &paths);
        session.set_skill_context(catalog.model_prompt());
        session.set_turn_instructions(self.manual.as_ref().map(|(_, text)| {
            format!("The user explicitly activated this skill. Apply it to the current request, subject to normal tool policy.\n{text}")
        }));
        self.visible = Some(catalog);
    }

    pub(super) fn user_catalog(&self, workspace: &Workspace) -> Value {
        self.catalog(workspace, &[]).list_user()
    }

    pub(super) fn prepare_activation(
        &self,
        workspace: &Workspace,
        id: &str,
        arguments: &str,
    ) -> Result<(String, String), Box<dyn Error>> {
        let catalog = self.catalog(workspace, &[]);
        let text = catalog.activate(id, arguments)?;
        Ok((catalog.activation_id(id)?.to_owned(), text))
    }

    pub(super) fn activate(&mut self, activation: (String, String)) {
        self.manual = Some(activation);
    }

    pub(super) fn activation(&self) -> Option<&(String, String)> {
        self.manual.as_ref()
    }

    pub(super) fn reset(&mut self) {
        self.manual = None;
        self.visible = None;
    }

    pub(super) fn invoke(&self, name: &str, args: Value) -> Option<Result<Value, Box<dyn Error>>> {
        let catalog = self.visible.as_ref()?;
        match name {
            "skills_list" => Some(catalog.list(args)),
            "skill_read" => Some(match &self.manual {
                Some((id, _)) => catalog.read_activated(args, id),
                None => catalog.read(args),
            }),
            _ => None,
        }
    }
}

fn observed_paths(workspace: &Workspace, messages: &[Message]) -> Vec<PathBuf> {
    let mut paths = BTreeSet::new();
    let mut calls = [].iter();
    for message in messages {
        let (call, data) = match message {
            Message::Assistant(assistant) => {
                calls = assistant.tool_calls.iter();
                continue;
            }
            Message::Tool(result) => {
                let Some(call) = calls.next().filter(|call| call.id == result.tool_call_id) else {
                    continue;
                };
                if !matches!(
                    call.name.as_str(),
                    "read" | "read_batch" | "glob" | "grep" | "write" | "edit" | "apply_patch"
                ) {
                    continue;
                }
                let Ok(data) = serde_json::from_str::<Value>(&result.content) else {
                    continue;
                };
                if data.get("error").is_some() || data["status"] == "publication_failed" {
                    continue;
                }
                (call, data)
            }
            _ => continue,
        };
        let mut add = |path: &str| {
            if paths.len() < 128
                && !path.contains(char::REPLACEMENT_CHARACTER)
                && let Ok(path) = workspace.resolve(Path::new(path))
            {
                paths.insert(path);
            }
        };
        match call.name.as_str() {
            "read" | "write" | "edit" => {
                if let Some(path) = call.arguments.get("path").and_then(Value::as_str) {
                    add(path);
                }
            }
            "read_batch" => {
                if let Some(results) = data["results"].as_array() {
                    for item in results {
                        if item
                            .get("result")
                            .is_some_and(|result| result.get("error").is_none())
                            && let Some(path) = item["path"].as_str()
                        {
                            add(path);
                        }
                    }
                }
            }
            "apply_patch" => {
                if let Some(written) = data["written"].as_array() {
                    for path in written.iter().filter_map(Value::as_str) {
                        add(path);
                    }
                }
            }
            "glob" | "grep" => {
                if let Some(directory) = call
                    .arguments
                    .get("path")
                    .or_else(|| call.arguments.get("directory"))
                    .and_then(Value::as_str)
                {
                    add(directory);
                }
                for rows in ["paths", "counts", "lines"]
                    .into_iter()
                    .filter_map(|key| data[key].as_array())
                {
                    for item in rows {
                        if let Some(path) = item.as_str().or_else(|| item["path"].as_str()) {
                            add(path);
                        }
                    }
                }
            }
            _ => unreachable!(),
        }
    }
    paths.into_iter().collect()
}
