//! Каталог сессий рабочего корня в среде.

use agentor_storage::{
    ConversationId, EnvironmentError, EnvironmentRoot, EnvironmentStore, GitContext, GitRef,
    NewSession, NewSessionEntry, NewSessionRecord, NewSessionState, ProjectId, RecordKind, Seq,
    SessionEntry, SessionId, SessionPreferences, SessionScope, StateKind, TitleSource, WorkspaceId,
};

type TestResult = Result<(), Box<dyn std::error::Error>>;

struct Fixture {
    root: EnvironmentRoot,
    store: EnvironmentStore,
    scope: SessionScope,
    _directory: tempfile::TempDir,
}

fn fixture() -> Result<Fixture, Box<dyn std::error::Error>> {
    let directory = tempfile::tempdir()?;
    let root = EnvironmentRoot::at(directory.path().join("environment"));
    let mut store = root.initialize()?;
    let project = ProjectId::new("project")?;
    store.create_project(project.clone(), "Project", 1)?;
    let workspace = WorkspaceId::new("workspace")?;
    store.register_workspace(&project, workspace.clone(), directory.path(), 1)?;
    Ok(Fixture {
        root,
        store,
        scope: SessionScope {
            workspace,
            git: GitContext::None,
        },
        _directory: directory,
    })
}

#[allow(clippy::expect_used, reason = "the fixture names are valid")]
fn create(
    store: &mut EnvironmentStore,
    scope: &SessionScope,
    name: &str,
    title: TitleSource<'_>,
    records: &[NewSessionEntry],
) -> Result<SessionEntry, EnvironmentError> {
    store.create_session(
        scope,
        NewSession {
            conversation: ConversationId::new(format!("conversation-{name}-{}", scope_tag(scope)))?,
            id: &SessionId::new(name).expect("name"),
            title,
            at_ms: 1,
            records,
        },
    )
}

fn scope_tag(scope: &SessionScope) -> &'static str {
    match scope.git {
        GitContext::None => "none",
        _ => "branch",
    }
}

#[test]
fn numbers_are_not_reused_and_a_hidden_session_frees_its_name() -> TestResult {
    let mut fixture = fixture()?;
    let Fixture { store, scope, .. } = &mut fixture;
    let first = create(store, scope, "a", TitleSource::Automatic(None), &[])?;
    let second = create(store, scope, "b", TitleSource::Automatic(None), &[])?;
    assert_eq!((first.number, second.number), (1, 2));
    assert_eq!(first.title, "Untitled");
    assert!(matches!(
        create(store, scope, "a", TitleSource::Automatic(None), &[]),
        Err(EnvironmentError::SessionExists { .. })
    ));

    assert!(store.select_session(&second.conversation, 7)?.active);
    assert!(matches!(
        store.hide_session(&second.conversation),
        Err(EnvironmentError::SessionSelected { .. })
    ));
    store.select_session(&first.conversation, 8)?;
    store.hide_session(&second.conversation)?;
    assert!(store.session_entry(&second.conversation)?.is_none());
    // Записи скрытой сессии остаются.
    assert!(store.conversation(&second.conversation)?.is_some());
    assert_eq!(store.sessions(scope)?.len(), 1);

    let scope = scope.clone();
    let again = store.create_session(
        &scope,
        NewSession {
            conversation: ConversationId::new("another")?,
            id: &SessionId::new("b")?,
            title: TitleSource::Automatic(None),
            at_ms: 1,
            records: &[],
        },
    )?;
    assert_eq!(again.number, 3);
    Ok(())
}

#[test]
fn git_areas_have_their_own_sessions_selection_and_preferences() -> TestResult {
    let mut fixture = fixture()?;
    let Fixture { store, scope, .. } = &mut fixture;
    let branch = SessionScope {
        git: GitContext::Branch(GitRef::new("refs/heads/topic")?),
        ..scope.clone()
    };
    let plain = create(store, scope, "a", TitleSource::Automatic(None), &[])?;
    let other = create(store, &branch, "b", TitleSource::Automatic(None), &[])?;
    store.select_session(&plain.conversation, 1)?;
    store.select_session(&other.conversation, 2)?;
    let list = |store: &EnvironmentStore, scope: &SessionScope| {
        store
            .sessions(scope)
            .map(|list| list.into_iter().map(|e| (e.number, e.active)).collect())
    };
    let (in_plain, in_branch): (Vec<_>, Vec<_>) = (list(store, scope)?, list(store, &branch)?);
    assert_eq!((in_plain, in_branch), (vec![(1, true)], vec![(2, true)]));

    let model = SessionPreferences {
        model: Some("provider/model".into()),
        mode: None,
    };
    store.remember_preferences(scope, &model)?;
    store.remember_preferences(
        scope,
        &SessionPreferences {
            model: None,
            mode: Some("mode".into()),
        },
    )?;
    assert_eq!(
        store.session_preferences(scope)?,
        SessionPreferences {
            model: Some("provider/model".into()),
            mode: Some("mode".into())
        }
    );
    assert_eq!(store.session_preferences(&branch)?, Default::default());
    // Предпочтения не сбивают выбранную сессию.
    assert!(store.sessions(scope)?[0].active);
    Ok(())
}

#[test]
fn a_suggestion_never_replaces_a_name_given_by_the_user() -> TestResult {
    let mut fixture = fixture()?;
    let Fixture { store, scope, .. } = &mut fixture;
    let entry = create(
        store,
        scope,
        "a",
        TitleSource::Automatic(Some("Default")),
        &[],
    )?;
    let id = &entry.conversation;
    assert!(!store.suggest_title(id, " \n ")?);
    assert!(store.suggest_title(id, " Fix the parser ")?);
    assert_eq!(store.session_entry(id)?.unwrap().title, "Fix the parser");
    assert!(matches!(
        store.rename_session(id, "  "),
        Err(EnvironmentError::BlankConversationTitle)
    ));
    // Подтверждение того же имени тоже закрепляет его.
    store.rename_session(id, "Fix the parser")?;
    assert!(!store.suggest_title(id, "Another")?);

    let named = create(store, scope, "b", TitleSource::User("Mine"), &[])?;
    assert!(!store.suggest_title(&named.conversation, "Another")?);
    Ok(())
}

#[test]
fn a_session_is_created_with_its_records_or_not_at_all() -> TestResult {
    let mut fixture = fixture()?;
    let Fixture { store, scope, .. } = &mut fixture;
    let record = |payload| {
        NewSessionEntry::Record(NewSessionRecord {
            at_ms: 1,
            kind: RecordKind::new("user_message").expect("kind"),
            attempt: None,
            parent_attempt: None,
            payload,
        })
    };
    let settings = NewSessionEntry::State(NewSessionState {
        at_ms: 1,
        kind: StateKind::new("settings")?,
        attempt: None,
        parent_attempt: None,
        payload: serde_json::json!({"mode": "read-only"}),
    });
    let text = record(serde_json::json!({"text": "hello"}));
    let broken = [text.clone(), record(serde_json::json!("not an object"))];
    assert!(create(store, scope, "a", TitleSource::Automatic(None), &broken).is_err());
    assert!(store.sessions(scope)?.is_empty());

    let entry = create(
        store,
        scope,
        "a",
        TitleSource::Automatic(None),
        &[text, settings],
    )?;
    assert_eq!(
        entry.settings,
        Some((Seq(2), serde_json::json!({"mode": "read-only"})))
    );
    assert_eq!(
        store.timeline(&entry.conversation, Seq(0))?.records.len(),
        2
    );
    Ok(())
}

#[test]
fn a_batch_is_atomic_and_guarded_by_the_revision() -> TestResult {
    let mut fixture = fixture()?;
    let Fixture { store, scope, .. } = &mut fixture;
    let id = create(store, scope, "a", TitleSource::Automatic(None), &[])?.conversation;
    let record = |payload| {
        NewSessionEntry::Record(NewSessionRecord {
            at_ms: 1,
            kind: RecordKind::new("effect_started").expect("kind"),
            attempt: None,
            parent_attempt: None,
            payload,
        })
    };
    let good = record(serde_json::json!({"n": 1}));
    let (revision, _) = store.session_head(&id)?;
    assert!(
        store
            .commit(&id, revision, &[good.clone(), record(serde_json::json!(1))])
            .is_err()
    );
    assert_eq!(store.session_head(&id)?, (revision, Seq(0)));
    assert_eq!(
        store.commit(&id, revision, &[good.clone(), good.clone()])?,
        [Seq(1), Seq(2)]
    );
    assert!(matches!(
        store.commit(&id, revision, &[good]),
        Err(EnvironmentError::RevisionConflict { .. })
    ));
    assert_eq!(store.records_of(&id, Seq(1), &["effect_started"])?.len(), 1);
    assert!(store.records_of(&id, Seq(0), &["turn_ended"])?.is_empty());
    Ok(())
}

#[test]
fn the_change_stamp_sees_another_connection() -> TestResult {
    let mut fixture = fixture()?;
    let stamp = fixture.store.change_stamp()?;
    assert_eq!(fixture.store.change_stamp()?, stamp);
    let mut other = fixture.root.open()?;
    create(
        &mut other,
        &fixture.scope,
        "a",
        TitleSource::Automatic(None),
        &[],
    )?;
    let seen = fixture.store.change_stamp()?;
    assert_ne!(seen, stamp);
    create(
        &mut fixture.store,
        &fixture.scope,
        "b",
        TitleSource::Automatic(None),
        &[],
    )?;
    assert_ne!(fixture.store.change_stamp()?, seen);
    Ok(())
}
