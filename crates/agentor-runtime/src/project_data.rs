//! The project behind a directory: its working root, Git area, local databases
//! and saved sessions, shared by CLI and embedded clients.
use crate::session_store::{SessionCatalog, SessionReadError, SharedEnvironment};
use crate::{
    WorkspaceRoot,
    application::{HistoryOptions, MemoryOptions, SessionServices},
    memory::{MemoryScope, ScopeId},
};
use agentor_storage::{EnvironmentRoot, HistoryWorkspaceId};
use std::{
    error::Error,
    fs,
    io::{self, Write},
    path::{Path, PathBuf},
};

pub use agentor_config::project_root;
pub(crate) use agentor_storage::project_local::{
    check_directory, check_file, database_path, ensure_directory,
};
type Result<T> = std::result::Result<T, Box<dyn Error>>;

/// Lists the project's saved conversations without bootstrapping a model or
/// registering the project in `environment`.
pub fn sessions(
    environment: &EnvironmentRoot,
    directory: &Path,
) -> Result<(WorkspaceRoot, Vec<agentor_storage::SessionEntry>)> {
    let root = workspace(directory, false)?;
    let entries = match saved_catalog(environment, &root)? {
        Some(catalog) => catalog.list()?,
        None => Vec::new(),
    };
    Ok((root, entries))
}

/// What a client shows of a saved session, without opening it or configuring
/// a model.
pub fn saved_transcript(
    environment: &EnvironmentRoot,
    directory: &Path,
    number: i64,
) -> Result<agentor_protocol::Transcript> {
    let root = workspace(directory, false)?;
    let catalog = saved_catalog(environment, &root)?.ok_or(SessionReadError::UnknownSession)?;
    let entry = catalog
        .entry(number)?
        .ok_or(SessionReadError::UnknownSession)?;
    let records = catalog.tape(&entry).records(agentor_storage::Seq(0))?;
    Ok(agentor_protocol::Transcript::saved(&records))
}

/// The catalog of a root the environment already knows.
pub(crate) fn saved_catalog(
    environment: &EnvironmentRoot,
    root: &WorkspaceRoot,
) -> Result<Option<SessionCatalog>> {
    Ok(SessionCatalog::find(
        SharedEnvironment::new(environment.open()?),
        root,
        git_context(root)?,
    )?)
}

/// Uses the same nearest marker as layered config. Callers that name a session
/// explicitly keep their directory as the workspace boundary.
pub fn workspace(directory: &Path, explicit: bool) -> Result<WorkspaceRoot> {
    let root = WorkspaceRoot::new(directory)?;
    if explicit {
        return Ok(root);
    }
    Ok(WorkspaceRoot::new(project_root(root.as_path())?)?)
}

fn memory_options(root: &Path, local: &Path) -> Result<MemoryOptions> {
    Ok(MemoryOptions {
        database: database_path(local, "memory")?,
        scope: memory_scope(root)?,
    })
}

/// The HEAD of the Git worktree rooted at `root`; `None` when the root is not
/// a Git worktree.
fn worktree_head(root: &Path) -> Result<Option<agentor_git::WorktreeHead>> {
    if !root.join(".git").try_exists()? {
        return Ok(None);
    }
    let Some(repository) = agentor_git::Repository::discover(root)? else {
        // A .git marker can also be used only to identify the configuration root.
        return Ok(None);
    };
    let canonical = WorkspaceRoot::new(root)?;
    let worktree = repository
        .worktrees()?
        .into_iter()
        .find(|tree| WorkspaceRoot::new(&tree.path).is_ok_and(|candidate| candidate == canonical))
        .ok_or("Git workspace not listed")?;
    Ok(Some(worktree.head))
}

fn memory_scope(root: &Path) -> Result<MemoryScope> {
    let project = ScopeId::new("project")?;
    let Some(head) = worktree_head(root)? else {
        return Ok(MemoryScope::Project(project));
    };
    let (kind, key) = match &head {
        agentor_git::WorktreeHead::Branch { reference, .. } => ("branch", reference.as_slice()),
        agentor_git::WorktreeHead::Detached {
            commit: Some(commit),
        } => ("detached", commit.as_bytes()),
        _ => return Err("Git workspace has no identifiable HEAD".into()),
    };
    Ok(MemoryScope::Worktree {
        project,
        worktree: ScopeId::new(format!("{kind}-{}", blake3::hash(key).to_hex()))?,
    })
}

/// The explicit Git area of a workspace root for the environment catalog: no
/// Git, the full branch reference or the commit of a detached HEAD. The
/// project memory of a worktree follows the same HEAD.
pub(crate) fn git_context(root: &WorkspaceRoot) -> Result<agentor_storage::GitContext> {
    use agentor_storage::{CommitId, GitContext, GitRef};
    Ok(match worktree_head(root.as_path())? {
        None => GitContext::None,
        Some(agentor_git::WorktreeHead::Branch { reference, .. }) => {
            GitContext::Branch(GitRef::new(String::from_utf8(reference)?)?)
        }
        Some(agentor_git::WorktreeHead::Detached {
            commit: Some(commit),
        }) => GitContext::Detached(CommitId::new(commit)?),
        Some(_) => return Err("Git workspace has no identifiable HEAD".into()),
    })
}

/// Resolves the default memory for this canonical workspace without creating directories.
pub(crate) fn project_memory_options(root: &Path) -> Result<MemoryOptions> {
    let project = root.join(".agentor");
    check_directory(&project)?;
    let local = project.join("local");
    check_directory(&local)?;
    memory_options(root, &local)
}

/// Prepares the default local area and checks the memory file and its sidecars.
pub(crate) fn prepare_project_memory_database(root: &WorkspaceRoot) -> io::Result<PathBuf> {
    database_path(&prepare_local_directory(root)?, "memory")
}

fn prepare_local_directory(root: &WorkspaceRoot) -> io::Result<PathBuf> {
    let project = root.as_path().join(".agentor");
    ensure_directory(&project)?;
    let local = project.join("local");
    ensure_directory(&local)?;
    let ignore = local.join(".gitignore");
    check_file(&ignore)?;
    match fs::File::create_new(&ignore) {
        Ok(mut file) => file.write_all(b"*\n")?,
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(e),
    }
    Ok(local)
}

/// Fills the project-local services the caller did not name — file history and
/// memory — and returns the key that authenticates saved modes.
pub(crate) fn attach_project(
    root: &WorkspaceRoot,
    home: Option<&Path>,
    services: &mut SessionServices,
) -> Result<ModeKey> {
    let key = root
        .as_path()
        .to_str()
        .ok_or("Project path must be UTF-8")?;
    let local = prepare_local_directory(root)?;
    if services.history.is_none() {
        services.history = Some(HistoryOptions {
            journal_database: database_path(&local, "history")?,
            version_database: database_path(&local, "versions")?,
            workspace: HistoryWorkspaceId::new("project")?,
        });
    }
    if services.memory.is_none() {
        services.memory = memory_options(root.as_path(), &local)
            .inspect_err(|_| agentor_diagnostics::warn!(event = "project_memory_unavailable"))
            .ok();
    }
    Ok(ModeKey {
        path: home.map(|h| h.join(".config/agentor/mode.key")),
        root: key.into(),
    })
}

/// One user-owned key. Saved settings cannot grant themselves write access:
/// an elevated mode is accepted only with a tag of this key for the session and
/// its root. Moving the project invalidates elevated modes.
#[derive(Clone)]
pub(crate) struct ModeKey {
    path: Option<PathBuf>,
    root: String,
}

impl ModeKey {
    pub fn tag(&self, id: &str, mode: &str, create: bool) -> Result<Option<String>> {
        let Some(path) = &self.path else {
            return Ok(None);
        };
        if create && !path.try_exists()? {
            let parent = path.parent().ok_or("Missing config directory")?;
            fs::create_dir_all(parent)?;
            let mut secret = [0u8; 32];
            getrandom::fill(&mut secret).map_err(|e| io::Error::other(e.to_string()))?;
            let mut file = tempfile::NamedTempFile::new_in(parent)?;
            file.write_all(&secret)?;
            if let Err(e) = file.persist_noclobber(path)
                && e.error.kind() != io::ErrorKind::AlreadyExists
            {
                return Err(e.error.into());
            }
        }
        let secret = match fs::read(path) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        let key = secret
            .as_slice()
            .try_into()
            .map_err(|_| "Invalid mode key")?;
        let message = serde_json::to_vec(&(&self.root, id, mode))?;
        Ok(Some(blake3::keyed_hash(key, &message).to_hex().to_string()))
    }
}
