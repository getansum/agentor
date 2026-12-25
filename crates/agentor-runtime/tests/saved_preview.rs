use agentor_runtime::{
    BootstrapOptions, application::SessionServices, interactive::InteractiveSessions,
    read_only_policy,
};
use std::{error::Error, path::Path};

#[test]
fn preview_leaves_focus_alone_and_declines_open_sessions() -> Result<(), Box<dyn Error>> {
    let directory = tempfile::tempdir()?;
    let root = directory.path();
    std::fs::write(
        root.join("config.toml"),
        "[defaults]\nmodel='fixture/default'\n[providers.fixture]\ntype='openai-compatible'\nbase_url='http://127.0.0.1:1/v1'\napi_key='fixture'\n[providers.fixture.models.default]\nid='local'",
    )?;
    let open = || {
        InteractiveSessions::open(
            BootstrapOptions {
                directory: root,
                home: None,
                config_path: Some(Path::new("config.toml")),
                profile: None,
                policy: read_only_policy(),
                environment: None,
            },
            SessionServices::default(),
            None,
        )
    };
    let (mut sessions, first) = open()?;
    first.session.set_goal("Restore saved work")?;
    let first_number = sessions.current().number;
    assert!(sessions.preview_saved_dialogue(first_number, 10)?.is_none());
    sessions.create("Other", false)?;
    drop(first);
    drop(sessions);

    let (mut sessions, _) = open()?;
    let other_number = sessions.current().number;
    assert!(sessions.preview_saved_dialogue(first_number, 10)?.is_some());
    assert_eq!(sessions.current().number, other_number);
    let active = sessions
        .list()?
        .into_iter()
        .find(|entry| entry.active)
        .unwrap();
    assert_eq!(active.number, other_number);
    // A warm preview reads the derived page without writing to the catalog.
    let warm = sessions.catalog_stamp()?;
    assert!(sessions.preview_saved_dialogue(first_number, 10)?.is_some());
    assert_eq!(sessions.catalog_stamp()?, warm);
    sessions.switch(first_number)?;
    assert!(sessions.preview_saved_dialogue(first_number, 10)?.is_none());
    Ok(())
}
