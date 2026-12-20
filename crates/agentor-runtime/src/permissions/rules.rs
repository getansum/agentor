//! Operator-owned path decisions. Never load grants from the checkout.
use std::path::{Path, PathBuf};

use agentor_protocol::{PathAccess, PathRule, PathScope, PermissionOperation, PermissionResponse};
use agentor_tools::Workspace;
use rusqlite::{Connection, params};

use super::{CancellationToken, PermissionError, PermissionRequests};
use crate::project_data::{database_path, ensure_directory};

#[cfg(test)]
mod tests;

pub struct ProjectRules {
    root: PathBuf,
    directory: PathBuf,
}

impl PermissionRequests {
    /// Management handle independent of turn lifetime and the shared request queue.
    pub fn for_project(root: &Path) -> Result<ProjectRules, PermissionError> {
        Ok(ProjectRules {
            root: root.canonicalize()?,
            directory: ProjectRules::private_directory().ok_or(PermissionError::Unavailable)?,
        })
    }

    pub(crate) async fn confirm_external_paths(
        &self,
        store: &ProjectRules,
        tool: String,
        access: PathAccess,
        paths: Vec<PathBuf>,
        cancellation: &CancellationToken,
    ) -> Result<Decisions, PermissionError> {
        let mut rules = store.decisions(access)?;
        let mut unknown = Vec::new();
        for path in &paths {
            match rules.decision(path) {
                Some(false) => return Err(PermissionError::Declined),
                Some(true) => (),
                None => unknown.push(path.clone()),
            }
        }
        if unknown.is_empty() {
            return Ok(rules);
        }
        let scopes = scopes(&unknown);
        let request = PermissionOperation::ExternalPaths {
            tool,
            paths: unknown,
            access,
            scopes: scopes.clone(),
        };
        match self.issue(request)?.response(cancellation).await? {
            PermissionResponse::Approve => (),
            PermissionResponse::Remember { scope, allow } if scopes.contains(&scope) => {
                store.set_rule(PathRule {
                    access,
                    scope,
                    allow,
                })?;
                if !allow {
                    return Err(PermissionError::Declined);
                }
            }
            _ => return Err(PermissionError::Declined),
        }
        // A decision in another client may have changed during the prompt.
        rules = store.decisions(access)?;
        if paths.iter().any(|p| !rules.permits_entry(p)) {
            return Err(PermissionError::Declined);
        }
        Ok(rules)
    }
}

fn scopes(paths: &[PathBuf]) -> Vec<PathScope> {
    paths[0]
        .ancestors()
        .filter(|path| path.parent().is_some() && path.to_str().is_some())
        .filter(|path| paths.iter().all(|p| p.starts_with(path)))
        .filter_map(|path| {
            let recursive = path.is_dir();
            (recursive || (paths.len() == 1 && paths[0] == path)).then(|| PathScope {
                path: path.to_owned(),
                recursive,
            })
        })
        .collect()
}

pub(crate) struct Decisions(Vec<PathRule>);

impl Decisions {
    fn decision(&self, path: &Path) -> Option<bool> {
        self.0
            .iter()
            .filter(|rule| {
                let scope = &rule.scope;
                if scope.recursive {
                    path.starts_with(&scope.path)
                } else {
                    path == scope.path && (!rule.allow || !path.is_dir())
                }
            })
            .max_by_key(|rule| (rule.scope.path.components().count(), !rule.scope.recursive))
            .map(|rule| rule.allow)
    }

    pub(crate) fn permits_entry(&self, path: &Path) -> bool {
        self.decision(path) != Some(false)
    }
}

impl ProjectRules {
    pub(crate) fn private_directory() -> Option<PathBuf> {
        Some(
            std::env::home_dir()?
                .canonicalize()
                .ok()?
                .join(".agentor/permissions"),
        )
    }

    fn connect(&self) -> Result<Connection, PermissionError> {
        ensure_directory(
            self.directory
                .parent()
                .ok_or(PermissionError::InvalidScope)?,
        )?;
        ensure_directory(&self.directory)?;
        let db = Connection::open(database_path(&self.directory, "paths")?)?;
        db.execute_batch(
            "CREATE TABLE IF NOT EXISTS rules (
            project BLOB NOT NULL, writing INTEGER NOT NULL, path TEXT NOT NULL,
            recursive INTEGER NOT NULL, allow INTEGER NOT NULL,
            PRIMARY KEY(project, writing, path, recursive))",
        )?;
        Ok(db)
    }

    fn key(&self) -> &[u8] {
        self.root.as_os_str().as_encoded_bytes()
    }

    fn decisions(&self, access: PathAccess) -> Result<Decisions, PermissionError> {
        Ok(Decisions(
            self.rules()?
                .into_iter()
                .filter(|rule| rule.access == access)
                .collect(),
        ))
    }

    pub fn rules(&self) -> Result<Vec<PathRule>, PermissionError> {
        if !self.directory.try_exists()? {
            return Ok(Vec::new());
        }
        let db = self.connect()?;
        let mut stmt = db.prepare("SELECT writing,path,recursive,allow FROM rules WHERE project=? ORDER BY path,writing,recursive")?;
        Ok(stmt
            .query_map([self.key()], |row| {
                Ok(PathRule {
                    access: if row.get(0)? {
                        PathAccess::Write
                    } else {
                        PathAccess::Read
                    },
                    scope: PathScope {
                        path: PathBuf::from(row.get::<_, String>(1)?),
                        recursive: row.get(2)?,
                    },
                    allow: row.get(3)?,
                })
            })?
            .collect::<Result<_, _>>()?)
    }

    /// Require the exact canonical name shown by the client, even for missing files.
    pub fn set_rule(&self, rule: PathRule) -> Result<(), PermissionError> {
        let path = &rule.scope.path;
        let workspace = Workspace::new(&self.root)?.for_file_tools();
        if !path.is_absolute()
            || path.parent().is_none()
            || workspace.file_tool_path(path)? != *path
            || workspace.allows_file_tool_path(path)
            || path.is_dir() != rule.scope.recursive
            || path.starts_with(&self.directory)
        {
            return Err(PermissionError::InvalidScope);
        }
        self.connect()?.execute(
            "INSERT OR REPLACE INTO rules(project,writing,path,recursive,allow) VALUES(?,?,?,?,?)",
            params![
                self.key(),
                rule.access == PathAccess::Write,
                path.to_str().ok_or(PermissionError::InvalidScope)?,
                rule.scope.recursive,
                rule.allow
            ],
        )?;
        Ok(())
    }

    pub fn remove_rule(&self, rule: &PathRule) -> Result<(), PermissionError> {
        self.connect()?.execute("DELETE FROM rules WHERE project=? AND writing=? AND path=? AND recursive=? AND allow=?",
            params![self.key(),rule.access == PathAccess::Write,rule.scope.path.to_str().ok_or(PermissionError::InvalidScope)?,rule.scope.recursive,rule.allow])?;
        Ok(())
    }
}
