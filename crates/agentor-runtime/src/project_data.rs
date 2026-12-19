//! Project-local persistence shared by CLI and embedded clients.
use crate::{
    WorkspaceRoot,
    application::{HistoryOptions, MemoryOptions, SessionServices},
    memory::{MemoryScope, ScopeId},
};
use agentor_storage::{HistoryWorkspaceId, SessionStore};
use std::{
    error::Error,
    fs,
    io::{self, Write},
    path::{Path, PathBuf},
};

pub use agentor_config::project_root;
pub(crate) const SESSION_PATH: &str = ".agentor/local/sessions.sqlite3";
type Result<T> = std::result::Result<T, Box<dyn Error>>;

/// List the project's saved conversations without bootstrapping a model or creating a database.
pub fn sessions(directory: &Path) -> Result<(WorkspaceRoot, Vec<agentor_storage::SessionEntry>)> {
    let root = workspace(directory, false)?;
    let project = root.as_path().join(".agentor");
    let local = project.join("local");
    for directory in [&project, &local] {
        match check_directory(directory) {
            Ok(()) => (),
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok((root, Vec::new())),
            Err(error) => return Err(error.into()),
        }
    }
    let database = database_path(&local, "sessions")?;
    let entries = match database.symlink_metadata() {
        Ok(_) => {
            SessionStore::catalog_existing(&database, &catalog_key(&memory_scope(root.as_path())?))?
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => Vec::new(),
        Err(error) => return Err(error.into()),
    };
    Ok((root, entries))
}

/// Page through a saved dialogue without opening a live session or configuring a model.
pub fn saved_dialogue_page(
    directory: &Path,
    number: i64,
    before: Option<&agentor_storage::DialogueCursor>,
    limit: usize,
) -> Result<crate::interactive::SavedDialoguePage> {
    let root = workspace(directory, false)?;
    let project = root.as_path().join(".agentor");
    check_directory(&project)?;
    let local = project.join("local");
    check_directory(&local)?;
    let database = database_path(&local, "sessions")?;
    database.symlink_metadata()?;
    let store = SessionStore::open(&database)?;
    let key = session_catalog_key(&root)?;
    Ok(crate::journal::Journal::dialogue_page(
        &store,
        &database,
        &root,
        &key,
        number,
        before.map_or(
            agentor_storage::DialoguePageStart::Latest,
            agentor_storage::DialoguePageStart::Older,
        ),
        limit,
    )?)
}

/// Uses the same nearest marker as layered config. Explicit journal callers
/// retain their original workspace boundary.
pub fn workspace(directory: &Path, explicit: bool) -> Result<WorkspaceRoot> {
    let root = WorkspaceRoot::new(directory)?;
    if explicit {
        return Ok(root);
    }
    Ok(WorkspaceRoot::new(project_root(root.as_path())?)?)
}

pub(crate) struct ProjectData {
    pub database: PathBuf,
    pub store: SessionStore,
    pub mode_key: ModeKey,
    pub catalog_key: String,
}

pub(crate) fn ensure_directory(path: &Path) -> io::Result<()> {
    let builder = &mut fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    if let Err(error) = builder.create(path)
        && error.kind() != io::ErrorKind::AlreadyExists
    {
        return Err(error);
    }
    check_directory(path)
}

fn check_directory(path: &Path) -> io::Result<()> {
    if !fs::symlink_metadata(path)?.is_dir() || path.canonicalize()? != path {
        return Err(io::Error::other(format!(
            "Expected a project-local directory: {}",
            path.display()
        )));
    }
    Ok(())
}

fn check_file(path: &Path) -> io::Result<()> {
    match path.symlink_metadata() {
        Ok(meta) if meta.is_file() && path.canonicalize()? == path => Ok(()),
        Ok(_) => Err(io::Error::other(format!(
            "Expected a regular project file: {}",
            path.display()
        ))),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    }
}

fn database_path(local: &Path, name: &str) -> io::Result<PathBuf> {
    for suffix in ["", "-journal", "-shm", "-wal"] {
        check_file(&local.join(format!("{name}.sqlite3{suffix}")))?;
    }
    Ok(local.join(format!("{name}.sqlite3")))
}

pub(crate) fn open_versions(root: &WorkspaceRoot) -> Result<agentor_storage::FileVersionStore> {
    let project = root.as_path().join(".agentor");
    check_directory(&project)?;
    let local = project.join("local");
    check_directory(&local)?;
    Ok(agentor_storage::FileVersionStore::open(database_path(
        &local, "versions",
    )?)?)
}

pub(crate) fn recorded_publication(
    root: &WorkspaceRoot,
    change_set: &agentor_storage::ChangeSetId,
) -> Result<Vec<agentor_storage::RecordedFileChange>> {
    let project = root.as_path().join(".agentor");
    check_directory(&project)?;
    let local = project.join("local");
    check_directory(&local)?;
    Ok(agentor_storage::FileHistoryStore::read_existing_change_set(
        &database_path(&local, "history")?,
        &HistoryWorkspaceId::new("project")?,
        change_set,
    )?)
}

fn memory_options(root: &Path, local: &Path) -> Result<MemoryOptions> {
    Ok(MemoryOptions {
        database: database_path(local, "memory")?,
        scope: memory_scope(root)?,
    })
}

fn memory_scope(root: &Path) -> Result<MemoryScope> {
    let project = ScopeId::new("project")?;
    if !root.join(".git").try_exists()? {
        return Ok(MemoryScope::Project(project));
    }
    let Some(repository) = agentor_git::Repository::discover(root)? else {
        // A .git marker can also be used only to identify the configuration root.
        return Ok(MemoryScope::Project(project));
    };
    let canonical = WorkspaceRoot::new(root)?;
    let worktree = repository
        .worktrees()?
        .into_iter()
        .find(|tree| WorkspaceRoot::new(&tree.path).is_ok_and(|candidate| candidate == canonical))
        .ok_or("Git workspace not listed")?;
    let (kind, key) = match &worktree.head {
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

/// Resolves the catalog namespace for a canonical workspace on its current Git branch.
pub fn session_catalog_key(root: &WorkspaceRoot) -> Result<String> {
    Ok(catalog_key(&memory_scope(root.as_path())?))
}

fn catalog_key(scope: &MemoryScope) -> String {
    match scope {
        MemoryScope::Worktree { worktree, .. } => format!("./{}", worktree.as_str()),
        _ => ".".into(),
    }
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

mod logs;
pub use logs::ProjectLogs;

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

impl ProjectData {
    pub fn open(
        root: &WorkspaceRoot,
        home: Option<&Path>,
        services: &mut SessionServices,
    ) -> Result<Self> {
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
        let scope = memory_scope(root.as_path())?;
        let catalog_key = catalog_key(&scope);
        if services.memory.is_none() {
            services.memory = database_path(&local, "memory")
                .map(|database| MemoryOptions { database, scope })
                .inspect_err(|_| tracing::warn!(event = "project_memory_unavailable"))
                .ok();
        }
        let database = database_path(&local, "sessions")?;
        let store = SessionStore::open(&database)?;
        let mode_key = ModeKey {
            path: home.map(|h| h.join(".config/agentor/mode.key")),
            root: key.into(),
        };
        Ok(Self {
            store,
            database,
            mode_key,
            catalog_key,
        })
    }
}

/// One user-owned key, no project registry. A checkout cannot grant itself write
/// access by shipping SQLite settings. Moving it invalidates elevated modes.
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
