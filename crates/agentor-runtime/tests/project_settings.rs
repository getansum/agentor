//! S: `conversation.default_model` of a project — which model a new
//! conversation starts on, who may change that, and how it is taken back.
//! No test contacts a provider.

use std::{error::Error, fs, path::Path};

use agentor_runtime::{
    BootstrapOptions, ClientKind, ModelSource, SessionHandle, SettingError, SettingKey,
    SettingRequest,
    application::{ConfiguredSession, EnvironmentRoot, SessionServices, environment_at},
    interactive::{InteractiveSessions, LaunchSession},
    read_only_policy,
    settings::{DefaultModelUnavailable, reset_default_model, saved_default_model},
};

const KEY: SettingKey = SettingKey::ConversationDefaultModel;
const X: &str = "fixture/x";
const Y: &str = "fixture/y";
const Z: &str = "fixture/z";

const CONFIG: &str = r#"
[defaults]
model='fixture/x'
[providers.fixture]
type='openai-compatible'
base_url='http://127.0.0.1:1/v1'
api_key='fixture'
[providers.fixture.models.x]
id='x'
[providers.fixture.models.y]
id='y'
[providers.fixture.models.z]
id='z'
[providers.second]
type='openai-compatible'
base_url='http://127.0.0.1:1/v1'
api_key='fixture'
[providers.second.models.x]
id='x'
[agents.pinned]
model='fixture/x'
instructions='Pinned'
[agents.floating]
model='current'
instructions='Floating'
"#;

type TestResult = Result<(), Box<dyn Error>>;

struct Fixture {
    home: tempfile::TempDir,
    project: tempfile::TempDir,
}

impl Fixture {
    fn new() -> Result<Self, Box<dyn Error>> {
        let fixture = Self {
            home: tempfile::tempdir()?,
            project: tempfile::tempdir()?,
        };
        fixture.configure(CONFIG)?;
        Ok(fixture)
    }

    fn configure(&self, config: &str) -> std::io::Result<()> {
        fs::write(self.project.path().join("config.toml"), config)
    }

    /// The environment both clients and the offline command share.
    fn environment(&self) -> EnvironmentRoot {
        EnvironmentRoot::at(self.home.path().join("environment"))
    }

    fn launch(
        &self,
        client: ClientKind,
        profile: Option<&str>,
        selection: LaunchSession,
    ) -> Result<(InteractiveSessions, ConfiguredSession), Box<dyn Error>> {
        self.launch_in(self.project.path(), client, profile, selection)
    }

    fn launch_in(
        &self,
        directory: &Path,
        client: ClientKind,
        profile: Option<&str>,
        selection: LaunchSession,
    ) -> Result<(InteractiveSessions, ConfiguredSession), Box<dyn Error>> {
        InteractiveSessions::launch(
            BootstrapOptions {
                directory,
                home: Some(self.home.path()),
                config_path: Some(Path::new("config.toml")),
                profile,
                policy: read_only_policy(),
            },
            SessionServices {
                client,
                environment: Some(environment_at(self.environment())?),
                ..Default::default()
            },
            None,
            false,
            selection,
        )
    }
}

fn model(session: &SessionHandle) -> Result<(String, ModelSource), Box<dyn Error>> {
    let model = session.inspect_session()?.model;
    Ok((model.key.ok_or("unknown model")?, model.source))
}

fn set(value: &str) -> SettingRequest {
    SettingRequest::Set {
        value: value.into(),
    }
}

fn new() -> LaunchSession {
    LaunchSession::New(String::new())
}

#[tokio::test]
async fn a_default_opens_new_conversations_of_its_project_from_any_client() -> TestResult {
    let f = Fixture::new()?;
    let (mut sessions, view) = f.launch(ClientKind::Cli, None, LaunchSession::Default)?;
    let old = sessions.current().number;
    let changed = view.session.change_setting(KEY, &set(Y))?.unwrap();
    assert_eq!((changed.before, changed.revision), (None, 1));
    assert!(!changed.proposed_by_model);
    // Saving is not applying: the open conversation keeps its model.
    assert_eq!(model(&view.session)?, (X.into(), ModelSource::Default));
    let created = sessions.create("Same client", false)?;
    assert_eq!(model(&created.session)?, (Y.into(), ModelSource::Project));
    // The same value again is not a change.
    assert_eq!(created.session.change_setting(KEY, &set(Y))?, None);
    drop((sessions, view, created));

    // Another client after a restart: new conversations only.
    let (mut sessions, view) = f.launch(ClientKind::Desktop, None, new())?;
    assert_eq!(model(&view.session)?, (Y.into(), ModelSource::Project));
    assert_eq!(
        model(&sessions.switch(old)?.session)?,
        (X.into(), ModelSource::Default)
    );
    drop((sessions, view));

    // The conversation records the reason and the revision it was made with.
    let connection =
        rusqlite::Connection::open(f.home.path().join("environment/environment.sqlite3"))?;
    let recorded: i64 = connection.query_row(
        "SELECT count(*) FROM session_state WHERE kind = 'settings'
            AND json_extract(payload, '$.payload.settings.model_source') = 'project'
            AND json_extract(payload, '$.payload.settings.setting_revision') = 1",
        [],
        |row| row.get(0),
    )?;
    assert_eq!(recorded, 2);

    // Project Q in the same environment is not affected.
    let other = tempfile::tempdir()?;
    fs::write(other.path().join("config.toml"), CONFIG)?;
    let (_, view) = f.launch_in(other.path(), ClientKind::Cli, None, new())?;
    assert_eq!(model(&view.session)?, (X.into(), ModelSource::Default));
    assert_eq!(view.session.setting(KEY)?.revision, 0);
    Ok(())
}

#[tokio::test]
async fn a_profile_with_its_own_model_outranks_the_default() -> TestResult {
    let f = Fixture::new()?;
    let (mut sessions, view) = f.launch(ClientKind::Cli, None, LaunchSession::Default)?;
    view.session.change_setting(KEY, &set(Y))?;
    let state = view.session.setting(KEY)?;
    assert_eq!(state.forecast.effective.as_deref(), Some(Y));
    assert_eq!(state.forecast.source, ModelSource::Project);

    // The forecast and the creation agree, and say what hides the setting.
    let pinned = sessions.change_profile(Some("pinned")).await?;
    let state = pinned.session.setting(KEY)?;
    assert_eq!(state.stored.as_deref(), Some(Y));
    assert_eq!(state.forecast.effective.as_deref(), Some(X));
    assert_eq!(state.forecast.shadowed_by, Some(ModelSource::Profile));
    let created = sessions.create("", false)?;
    assert_eq!(model(&created.session)?, (X.into(), ModelSource::Profile));

    // A profile that keeps the current model leaves the choice to the project.
    sessions.change_profile(Some("floating")).await?;
    let created = sessions.create("", false)?;
    assert_eq!(model(&created.session)?, (Y.into(), ModelSource::Project));
    drop((sessions, view, pinned, created));

    for (profile, expected) in [
        ("pinned", (X, ModelSource::Profile)),
        ("floating", (Y, ModelSource::Project)),
    ] {
        let (_, view) = f.launch(ClientKind::Cli, Some(profile), new())?;
        assert_eq!(model(&view.session)?, (expected.0.into(), expected.1));
    }
    Ok(())
}

#[tokio::test]
async fn a_reset_removes_the_value_instead_of_copying_the_inherited_one() -> TestResult {
    let f = Fixture::new()?;
    let (mut sessions, view) = f.launch(ClientKind::Cli, None, LaunchSession::Default)?;
    let session = &view.session;
    // An own value equal to the inherited one is still an own value.
    assert!(session.change_setting(KEY, &set(X))?.is_some());
    assert_eq!(session.setting(KEY)?.forecast.source, ModelSource::Project);
    session.change_setting(KEY, &set(Y))?;
    let started = sessions.create("", false)?;
    assert_eq!(model(&started.session)?, (Y.into(), ModelSource::Project));

    let reset = started
        .session
        .change_setting(KEY, &SettingRequest::Reset {})?
        .unwrap();
    assert_eq!((reset.after, reset.revision), (None, 3));
    assert_eq!(
        started
            .session
            .change_setting(KEY, &SettingRequest::Reset {})?,
        None
    );
    // The model of the current conversation came from the setting; it does not
    // carry the removed value over.
    let state = started.session.setting(KEY)?;
    assert_eq!(state.forecast.effective.as_deref(), Some(X));
    let created = sessions.create("", false)?;
    assert_eq!(model(&created.session)?, (X.into(), ModelSource::Default));
    Ok(())
}

#[tokio::test]
async fn a_model_selected_by_hand_ranks_below_the_project_default() -> TestResult {
    let f = Fixture::new()?;
    let (mut sessions, _) = f.launch(ClientKind::Cli, None, LaunchSession::Default)?;
    let view = sessions.change_model(Some(Z)).await?;
    assert_eq!(
        view.session.setting(KEY)?.forecast.effective.as_deref(),
        Some(Z)
    );
    view.session.change_setting(KEY, &set(Y))?;
    let created = sessions.create("", false)?;
    assert_eq!(model(&created.session)?, (Y.into(), ModelSource::Project));
    // The explicit choice still rules its own conversation.
    let chosen = sessions.change_model(Some(Z)).await?;
    assert_eq!(model(&chosen.session)?, (Z.into(), ModelSource::Explicit));
    Ok(())
}

#[tokio::test]
async fn an_undo_is_only_for_the_latest_change() -> TestResult {
    let f = Fixture::new()?;
    let (_cli, view) = f.launch(ClientKind::Cli, None, LaunchSession::Default)?;
    let session = &view.session;
    let undo = |change: &str| {
        session.change_setting(
            KEY,
            &SettingRequest::Revert {
                change_id: change.into(),
            },
        )
    };
    let first = session.change_setting(KEY, &set(Y))?.unwrap();
    let second = session.change_setting(KEY, &set(Z))?.unwrap();
    assert_eq!(undo(&first.change_id), Err(SettingError::NotRevertible));
    let undone = undo(&second.change_id)?.unwrap();
    assert_eq!(undone.after.as_deref(), Some(Y));
    assert_eq!(undone.reverts.as_deref(), Some(second.change_id.as_str()));
    assert_eq!(undone.revision, 3);
    assert_eq!(
        session
            .setting_changes(KEY, None, 10)?
            .iter()
            .map(|change| change.revision)
            .collect::<Vec<_>>(),
        [3, 2, 1]
    );
    Ok(())
}

/// Undoing the first change returns to "no own value": the conversation then
/// inherits what is configured today, not what was configured at the time.
#[tokio::test]
async fn an_undo_to_no_value_inherits_the_present_default() -> TestResult {
    let f = Fixture::new()?;
    let (cli, view) = f.launch(ClientKind::Cli, None, LaunchSession::Default)?;
    let change = view.session.change_setting(KEY, &set(Y))?.unwrap();
    drop((cli, view));
    f.configure(&CONFIG.replacen("model='fixture/x'", "model='fixture/z'", 1))?;
    let (mut sessions, view) = f.launch(ClientKind::Cli, None, new())?;
    view.session.change_setting(
        KEY,
        &SettingRequest::Revert {
            change_id: change.change_id,
        },
    )?;
    let created = sessions.create("", false)?;
    assert_eq!(model(&created.session)?, (Z.into(), ModelSource::Default));
    Ok(())
}

#[tokio::test]
async fn only_models_of_the_same_connection_are_accepted() -> TestResult {
    let f = Fixture::new()?;
    let (_sessions, view) = f.launch(ClientKind::Cli, None, LaunchSession::Default)?;
    for hidden in ["second/x", "fixture/missing", ""] {
        assert_eq!(
            view.session.change_setting(KEY, &set(hidden)),
            Err(SettingError::NotFound),
            "{hidden:?}"
        );
    }
    assert_eq!(view.session.setting(KEY)?.revision, 0);
    Ok(())
}

/// The winner is not silently replaced: nothing is created, the existing
/// conversations open, and the operator recovers with or without a model.
#[tokio::test]
async fn an_unavailable_default_stops_a_new_conversation_and_can_be_reset() -> TestResult {
    let f = Fixture::new()?;
    let (cli, view) = f.launch(ClientKind::Cli, None, LaunchSession::Default)?;
    view.session.change_setting(KEY, &set(Y))?;
    drop((cli, view));
    f.configure(&CONFIG.replace("[providers.fixture.models.y]\nid='y'\n", ""))?;

    let error = f.launch(ClientKind::Cli, None, new()).err().unwrap();
    let error = error.downcast::<DefaultModelUnavailable>()?;
    assert_eq!(error.model, Y);

    let (mut sessions, view) = f.launch(ClientKind::Desktop, None, LaunchSession::Default)?;
    let state = view.session.setting(KEY)?;
    assert!(!state.available);
    assert_eq!(state.forecast.effective.as_deref(), Some(Y));
    let before = sessions.list()?.len();
    assert!(sessions.create("", false).is_err());
    assert_eq!(sessions.list()?.len(), before);

    // Undoing the removal of a value that cannot be used is refused.
    let reset = view
        .session
        .change_setting(KEY, &SettingRequest::Reset {})?
        .unwrap();
    assert_eq!(
        view.session.change_setting(
            KEY,
            &SettingRequest::Revert {
                change_id: reset.change_id
            }
        ),
        Err(SettingError::ValueUnavailable(Y.into()))
    );
    assert_eq!(
        model(&sessions.create("", false)?.session)?,
        (X.into(), ModelSource::Default)
    );
    Ok(())
}

#[tokio::test]
async fn the_operator_recovers_without_a_configuration() -> TestResult {
    let f = Fixture::new()?;
    let directory = f.project.path();
    // A project the environment does not know has no value and gets none.
    environment_at(f.environment())?;
    let saved = saved_default_model(&f.environment(), directory, 5)?;
    assert_eq!((saved.model, saved.changes.len()), (None, 0));
    assert_eq!(
        reset_default_model(&f.environment(), directory, ClientKind::Cli)?,
        None
    );

    let (cli, view) = f.launch(ClientKind::Cli, None, LaunchSession::Default)?;
    view.session.change_setting(KEY, &set(Y))?;
    drop((cli, view));
    f.configure("not a configuration")?;
    let saved = saved_default_model(&f.environment(), directory, 5)?;
    assert_eq!(saved.model.as_deref(), Some(Y));
    let reset = reset_default_model(&f.environment(), directory, ClientKind::Cli)?.unwrap();
    assert_eq!((reset.before.as_deref(), reset.after), (Some(Y), None));
    assert_eq!(
        reset_default_model(&f.environment(), directory, ClientKind::Cli)?,
        None
    );
    Ok(())
}

/// Two clients of one project: the later read sees the other's decision.
#[tokio::test]
async fn a_change_of_another_client_is_seen_without_a_restart() -> TestResult {
    let f = Fixture::new()?;
    let (_cli, cli) = f.launch(ClientKind::Cli, None, LaunchSession::Default)?;
    let (mut desktop, view) = f.launch(ClientKind::Desktop, None, new())?;
    let stamp = desktop.catalog_stamp()?;
    let first = cli.session.change_setting(KEY, &set(Y))?.unwrap();
    assert_ne!(desktop.catalog_stamp()?, stamp);
    assert_eq!(view.session.setting(KEY)?.stored.as_deref(), Some(Y));
    view.session.change_setting(KEY, &set(Z))?;
    // The first client can no longer undo over the later decision.
    assert_eq!(
        cli.session.change_setting(
            KEY,
            &SettingRequest::Revert {
                change_id: first.change_id
            }
        ),
        Err(SettingError::NotRevertible)
    );
    assert_eq!(
        model(&desktop.create("", false)?.session)?,
        (Z.into(), ModelSource::Project)
    );
    Ok(())
}
