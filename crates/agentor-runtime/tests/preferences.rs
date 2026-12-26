use std::{error::Error, fs, path::Path};

use agentor_runtime::{
    BootstrapOptions, PermissionMode,
    application::{EnvironmentRoot, SessionServices, environment_at},
    interactive::{InteractiveSessions, LaunchSession},
    read_only_policy,
};

#[tokio::test]
async fn new_sessions_remember_explicit_choices_not_focus() -> Result<(), Box<dyn Error>> {
    let dir = tempfile::tempdir()?;
    let home = tempfile::tempdir()?;
    let root = dir.path();
    let config = r#"
[defaults]
model='fixture/base'
[providers.fixture]
type='openai-compatible'
base_url='http://127.0.0.1:1/v1'
api_key='fixture'
[providers.fixture.models.base]
id='base'
[providers.fixture.models.other]
id='other'
"#;
    fs::write(root.join("config.toml"), config)?;
    let launch = |selection, mode| {
        InteractiveSessions::launch(
            BootstrapOptions {
                directory: root,
                home: Some(home.path()),
                config_path: Some(Path::new("config.toml")),
                profile: None,
                policy: read_only_policy(),
            },
            SessionServices {
                environment: environment_at(EnvironmentRoot::at(root.join("environment"))).ok(),
                ..Default::default()
            },
            mode,
            false,
            selection,
        )
    };
    let new = || LaunchSession::New("fresh".into());
    let (mut sessions, view) = launch(LaunchSession::Default, None)?;
    assert_eq!(
        view.session.permission_policy()?.mode(),
        PermissionMode::ReadWrite
    );
    let original = sessions.current().number;
    let fresh = sessions.create("another", false)?;
    assert_eq!(
        fresh.session.permission_policy()?.mode(),
        PermissionMode::ReadWrite
    );
    let view = sessions.switch(original)?;
    sessions.change_mode(PermissionMode::ReadOnly)?;
    assert_eq!(
        view.session.permission_policy()?.mode(),
        PermissionMode::ReadOnly
    );
    let fresh = sessions.create("with remembered mode", false)?;
    assert_eq!(
        fresh.session.permission_policy()?.mode(),
        PermissionMode::ReadOnly
    );
    sessions.change_mode(PermissionMode::ReadWrite)?;
    sessions.change_model(Some("fixture/other")).await?;
    assert!(sessions.change_model(Some("missing/model")).await.is_err());
    let old = sessions.switch(original)?;
    assert_eq!(sessions.model(), Some("fixture/base"));
    assert_eq!(
        old.session.permission_policy()?.mode(),
        PermissionMode::ReadOnly
    );
    let fork = sessions.create("fork", true)?;
    assert_eq!(sessions.model(), Some("fixture/base"));
    assert_eq!(
        fork.session.permission_policy()?.mode(),
        PermissionMode::ReadOnly
    );
    let fresh = sessions.create("fresh", false)?;
    assert_eq!(sessions.model(), Some("fixture/other"));
    assert_eq!(
        fresh.session.permission_policy()?.mode(),
        PermissionMode::ReadWrite
    );
    drop(sessions);

    let (sessions, view) = launch(LaunchSession::Resume(original), None)?;
    assert_eq!(sessions.model(), Some("fixture/base"));
    assert_eq!(
        view.session.permission_policy()?.mode(),
        PermissionMode::ReadOnly
    );
    drop(sessions);
    let (sessions, view) = launch(new(), None)?;
    assert_eq!(sessions.model(), Some("fixture/other"));
    assert_eq!(
        view.session.permission_policy()?.mode(),
        PermissionMode::ReadWrite
    );
    drop(sessions);

    fs::remove_file(home.path().join(".config/agentor/mode.key"))?;
    let (_, view) = launch(new(), None)?;
    assert_eq!(
        view.session.permission_policy()?.mode(),
        PermissionMode::ReadOnly
    );
    launch(new(), Some(PermissionMode::ReadWrite))?;
    fs::write(
        root.join("config.toml"),
        config
            .split("[providers.fixture.models.other]")
            .next()
            .unwrap(),
    )?;
    let (sessions, view) = launch(new(), None)?;
    assert_eq!(sessions.model(), Some("fixture/base"));
    assert_eq!(
        view.session.permission_policy()?.mode(),
        PermissionMode::ReadWrite
    );
    Ok(())
}
