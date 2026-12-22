//! Каталог среды: проекты, рабочие корни и диалоги. Инварианты — из таблицы
//! «Ответственность и связи» `docs/environment-storage.md`: повтор регистрации
//! без дублей, одна активная привязка на канонический корень, неизменная
//! область диалога.

use std::path::{Path, PathBuf};

use agentor_storage::{
    CommitId, ConversationFilter, ConversationId, ConversationRecord, ConversationScope,
    EnvironmentError, EnvironmentRoot, EnvironmentStore, GitContext, GitRef, ProjectId,
    WorkspaceId,
};

struct Fixture {
    #[allow(dead_code)]
    directory: tempfile::TempDir,
    root: EnvironmentRoot,
    store: EnvironmentStore,
}

fn initialized() -> Result<Fixture, Box<dyn std::error::Error>> {
    let directory = tempfile::tempdir()?;
    let root = EnvironmentRoot::at(directory.path().join("environment"));
    let store = root.initialize()?;
    Ok(Fixture {
        directory,
        root,
        store,
    })
}

fn absolute(directory: &Path, name: &str) -> PathBuf {
    let path = directory.join(name);
    assert!(path.is_absolute());
    path
}

#[test]
fn projects_are_created_once_and_listed() -> Result<(), Box<dyn std::error::Error>> {
    let mut fixture = initialized()?;
    fixture
        .store
        .create_project(ProjectId::new("older")?, "Older", 1)?;
    fixture
        .store
        .create_project(ProjectId::new("newer")?, "Newer", 2)?;

    let projects = fixture.store.projects()?;
    assert_eq!(
        projects
            .iter()
            .map(|record| record.id.as_str())
            .collect::<Vec<_>>(),
        ["newer", "older"]
    );
    assert_eq!(projects[0].name, "Newer");

    assert!(matches!(
        fixture
            .store
            .create_project(ProjectId::new("newer")?, "Again", 3),
        Err(EnvironmentError::DuplicateProject { .. })
    ));
    assert!(matches!(
        fixture
            .store
            .create_project(ProjectId::new("blank")?, "  ", 3),
        Err(EnvironmentError::BlankProjectName)
    ));
    Ok(())
}

#[test]
fn workspace_registration_is_idempotent_and_moves_with_a_revision()
-> Result<(), Box<dyn std::error::Error>> {
    let mut fixture = initialized()?;
    fixture
        .store
        .create_project(ProjectId::new("shop")?, "Shop", 1)?;
    let shop = ProjectId::new("shop")?;
    let original = absolute(fixture.root.as_path(), "backend");

    let first =
        fixture
            .store
            .register_workspace(&shop, WorkspaceId::new("backend")?, &original, 2)?;
    assert_eq!(first.binding_revision, 1);
    assert_eq!(first.canonical_path, original);

    let repeated =
        fixture
            .store
            .register_workspace(&shop, WorkspaceId::new("backend")?, &original, 3)?;
    assert_eq!(repeated, first);
    assert_eq!(fixture.store.projects()?.len(), 1);

    // Подтверждённый перенос сохраняет ID и меняет ревизию привязки.
    let moved = absolute(fixture.root.as_path(), "backend-moved");
    let rebound =
        fixture
            .store
            .register_workspace(&shop, WorkspaceId::new("backend")?, &moved, 4)?;
    assert_eq!(rebound.workspace, first.workspace);
    assert_eq!(rebound.binding_revision, 2);
    assert_eq!(rebound.canonical_path, moved);

    let by_id = fixture.store.workspace(&WorkspaceId::new("backend")?)?;
    assert_eq!(by_id, Some(rebound.clone()));
    assert_eq!(fixture.store.workspace_by_path(&moved)?, Some(rebound));
    assert_eq!(fixture.store.workspace_by_path(&original)?, None);
    Ok(())
}

#[test]
fn canonical_path_has_one_active_binding() -> Result<(), Box<dyn std::error::Error>> {
    let mut fixture = initialized()?;
    fixture
        .store
        .create_project(ProjectId::new("shop")?, "Shop", 1)?;
    fixture
        .store
        .create_project(ProjectId::new("docs")?, "Docs", 1)?;
    let shop = ProjectId::new("shop")?;
    let docs = ProjectId::new("docs")?;
    let backend = absolute(fixture.root.as_path(), "backend");

    fixture
        .store
        .register_workspace(&shop, WorkspaceId::new("backend")?, &backend, 2)?;

    // Копия каталога получает другой ID, а не старую запись.
    assert!(matches!(
        fixture
            .store
            .register_workspace(&shop, WorkspaceId::new("backend-copy")?, &backend, 2),
        Err(EnvironmentError::WorkspacePathConflict { .. })
    ));
    // В другом проекте путь так же не может быть связан повторно.
    assert!(matches!(
        fixture
            .store
            .register_workspace(&docs, WorkspaceId::new("docs-backend")?, &backend, 2),
        Err(EnvironmentError::WorkspacePathConflict { .. })
    ));
    // Незаметный перенос корня в другой проект отклоняется.
    let moved = absolute(fixture.root.as_path(), "backend-moved");
    assert!(matches!(
        fixture
            .store
            .register_workspace(&docs, WorkspaceId::new("backend")?, &moved, 2),
        Err(EnvironmentError::WorkspaceProjectMismatch { .. })
    ));
    assert!(matches!(
        fixture.store.register_workspace(
            &ProjectId::new("missing")?,
            WorkspaceId::new("w")?,
            &backend,
            2
        ),
        Err(EnvironmentError::UnknownProject { .. })
    ));
    Ok(())
}

#[test]
fn workspace_paths_are_validated() -> Result<(), Box<dyn std::error::Error>> {
    let mut fixture = initialized()?;
    fixture
        .store
        .create_project(ProjectId::new("shop")?, "Shop", 1)?;
    let shop = ProjectId::new("shop")?;

    assert!(matches!(
        fixture.store.register_workspace(
            &shop,
            WorkspaceId::new("relative")?,
            Path::new("relative/path"),
            1
        ),
        Err(EnvironmentError::RelativeWorkspacePath { .. })
    ));
    assert!(matches!(
        fixture
            .store
            .register_workspace(&shop, WorkspaceId::new("empty")?, Path::new(""), 1),
        Err(EnvironmentError::InvalidWorkspacePath { .. })
    ));
    Ok(())
}

#[cfg(unix)]
#[test]
fn workspace_path_keeps_the_platform_representation() -> Result<(), Box<dyn std::error::Error>> {
    use std::os::unix::ffi::OsStrExt;

    let mut fixture = initialized()?;
    fixture
        .store
        .create_project(ProjectId::new("shop")?, "Shop", 1)?;
    let shop = ProjectId::new("shop")?;
    let path = PathBuf::from(std::ffi::OsStr::from_bytes(b"/tmp/\xffnon-utf8"));

    let binding = fixture
        .store
        .register_workspace(&shop, WorkspaceId::new("raw")?, &path, 1)?;
    let stored = fixture.store.workspace(&WorkspaceId::new("raw")?)?;
    assert_eq!(
        stored
            .as_ref()
            .map(|record| record.canonical_path.as_os_str().as_bytes()),
        Some(b"/tmp/\xffnon-utf8".as_slice())
    );
    assert_eq!(stored.as_ref(), Some(&binding));
    Ok(())
}

fn workspace_scope(
    workspace: &str,
    git: GitContext,
) -> Result<ConversationScope, Box<dyn std::error::Error>> {
    Ok(ConversationScope::Workspace {
        workspace: WorkspaceId::new(workspace)?,
        git,
    })
}

#[test]
fn conversations_keep_their_immutable_scope() -> Result<(), Box<dyn std::error::Error>> {
    let mut fixture = initialized()?;
    fixture
        .store
        .create_project(ProjectId::new("shop")?, "Shop", 1)?;
    fixture.store.register_workspace(
        &ProjectId::new("shop")?,
        WorkspaceId::new("backend")?,
        &absolute(fixture.root.as_path(), "backend"),
        2,
    )?;

    let system = fixture.store.create_conversation(
        ConversationId::new("system")?,
        ConversationScope::System,
        None,
        3,
    )?;
    assert_eq!(system.scope, ConversationScope::System);
    assert_eq!(system.created_seq, 1);

    let branch = fixture.store.create_conversation(
        ConversationId::new("branch")?,
        workspace_scope(
            "backend",
            GitContext::Branch(GitRef::new("refs/heads/main")?),
        )?,
        Some("Login"),
        4,
    )?;
    let detached = fixture.store.create_conversation(
        ConversationId::new("detached")?,
        workspace_scope(
            "backend",
            GitContext::Detached(CommitId::new("a".repeat(40))?),
        )?,
        None,
        5,
    )?;
    let without_git = fixture.store.create_conversation(
        ConversationId::new("plain")?,
        workspace_scope("backend", GitContext::None)?,
        None,
        6,
    )?;

    for (id, expected) in [
        ("branch", &branch),
        ("detached", &detached),
        ("plain", &without_git),
        ("system", &system),
    ] {
        let record = fixture.store.conversation(&ConversationId::new(id)?)?;
        assert_eq!(
            record.as_ref().map(|record| &record.scope),
            Some(&expected.scope)
        );
        assert_eq!(
            record.and_then(|record| record.title).as_deref(),
            expected.title.as_deref()
        );
    }

    assert!(matches!(
        fixture.store.create_conversation(
            ConversationId::new("missing")?,
            workspace_scope("nowhere", GitContext::None)?,
            None,
            7
        ),
        Err(EnvironmentError::UnknownWorkspace { .. })
    ));
    assert!(matches!(
        GitRef::new("main"),
        Err(EnvironmentError::InvalidGitRef)
    ));
    assert!(matches!(
        CommitId::new("A".repeat(40)),
        Err(EnvironmentError::InvalidCommitId)
    ));
    Ok(())
}

#[test]
fn conversation_titles_are_validated() -> Result<(), Box<dyn std::error::Error>> {
    let mut fixture = initialized()?;

    assert!(matches!(
        fixture.store.create_conversation(
            ConversationId::new("c")?,
            ConversationScope::System,
            Some("  "),
            1
        ),
        Err(EnvironmentError::BlankConversationTitle)
    ));

    fixture.store.create_conversation(
        ConversationId::new("c")?,
        ConversationScope::System,
        Some(" Login "),
        1,
    )?;
    assert_eq!(
        fixture
            .store
            .conversation(&ConversationId::new("c")?)?
            .and_then(|record| record.title),
        Some("Login".to_owned())
    );

    fixture
        .store
        .rename_conversation(&ConversationId::new("c")?, Some("Checkout"))?;
    assert_eq!(
        fixture
            .store
            .conversation(&ConversationId::new("c")?)?
            .and_then(|record| record.title),
        Some("Checkout".to_owned())
    );
    assert!(matches!(
        fixture
            .store
            .rename_conversation(&ConversationId::new("c")?, Some(" ")),
        Err(EnvironmentError::BlankConversationTitle)
    ));
    assert!(matches!(
        fixture
            .store
            .rename_conversation(&ConversationId::new("ghost")?, Some("Ghost")),
        Err(EnvironmentError::UnknownConversation { .. })
    ));
    Ok(())
}

#[test]
fn catalog_is_ordered_by_activity() -> Result<(), Box<dyn std::error::Error>> {
    let mut fixture = initialized()?;
    fixture
        .store
        .create_project(ProjectId::new("shop")?, "Shop", 1)?;
    fixture.store.register_workspace(
        &ProjectId::new("shop")?,
        WorkspaceId::new("backend")?,
        &absolute(fixture.root.as_path(), "backend"),
        2,
    )?;
    let backend = WorkspaceId::new("backend")?;

    for (name, activity) in [("a", 100), ("b", 300), ("c", 200)] {
        fixture.store.create_conversation(
            ConversationId::new(name)?,
            workspace_scope("backend", GitContext::None)?,
            None,
            activity,
        )?;
    }
    fixture.store.create_conversation(
        ConversationId::new("sys")?,
        ConversationScope::System,
        None,
        50,
    )?;

    let ids = |records: Vec<ConversationRecord>| -> Vec<String> {
        records
            .into_iter()
            .map(|record| record.id.as_str().to_owned())
            .collect()
    };

    assert_eq!(
        ids(fixture.store.conversations(ConversationFilter::All)?),
        ["b", "c", "a", "sys"]
    );
    assert_eq!(
        ids(fixture
            .store
            .conversations(ConversationFilter::Workspace(&backend))?),
        ["b", "c", "a"]
    );
    assert_eq!(
        ids(fixture.store.conversations(ConversationFilter::System)?),
        ["sys"]
    );

    // Равная активность: новее созданный выше.
    fixture.store.create_conversation(
        ConversationId::new("late")?,
        workspace_scope("backend", GitContext::None)?,
        None,
        300,
    )?;
    assert_eq!(
        ids(fixture
            .store
            .conversations(ConversationFilter::Workspace(&backend))?)
        .first()
        .map(String::as_str),
        Some("late")
    );

    fixture
        .store
        .touch_conversation(&ConversationId::new("a")?, 400)?;
    assert_eq!(
        ids(fixture
            .store
            .conversations(ConversationFilter::Workspace(&backend))?)
        .first()
        .map(String::as_str),
        Some("a")
    );
    assert!(matches!(
        fixture
            .store
            .touch_conversation(&ConversationId::new("ghost")?, 1),
        Err(EnvironmentError::UnknownConversation { .. })
    ));
    Ok(())
}
