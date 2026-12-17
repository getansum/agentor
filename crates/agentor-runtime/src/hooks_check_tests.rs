use std::fs;

use super::*;

const CONFIG: &str = r#"
[[hooks]]
id = "z-observe"
event = "before-write"
under = "generated"

[[hooks]]
id = "z-deny"
event = "before-write"
under = "generated"
deny = "private scoped denial"

[[hooks]]
id = "global-deny"
event = "before-write"
priority = -1
deny = "private global denial"

[[hooks]]
id = "a-observe"
event = "before-write"

[[hooks]]
id = "a-deny"
event = "before-write"
under = "generated"
deny = "private second scoped denial"

[[hooks]]
id = "after"
event = "after-write"
under = "generated"

[[hooks]]
id = "done"
event = "task-finished"
"#;

#[test]
fn preview_returns_ordered_ids_for_each_event_without_accessing_write_path() {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("hooks.toml");
    fs::write(&config, CONFIG).unwrap();

    let generated = ProjectPath::new("generated/absent.rs").unwrap();
    let before = preview(&config, &Event::BeforeWrite(generated.clone())).unwrap();
    assert_eq!(
        before.to_string(),
        "Observers: 2\n  \"a-observe\"\n  \"z-observe\"\nDenials: 3\n  \"global-deny\"\n  \"a-deny\"\n  \"z-deny\""
    );
    assert!(!format!("{before:?}").contains("private"));

    let similar_prefix = ProjectPath::new("generated-other/absent.rs").unwrap();
    let before = preview(&config, &Event::BeforeWrite(similar_prefix.clone())).unwrap();
    assert_eq!(
        before.to_string(),
        "Observers: 1\n  \"a-observe\"\nDenials: 1\n  \"global-deny\""
    );

    let after = preview(&config, &Event::AfterWrite(generated)).unwrap();
    assert_eq!(after.to_string(), "Observers: 1\n  \"after\"\nDenials: 0");
    let unmatched = preview(&config, &Event::AfterWrite(similar_prefix)).unwrap();
    assert_eq!(unmatched.to_string(), "Observers: 0\nDenials: 0");
    let finished = preview(&config, &Event::TaskFinished).unwrap();
    assert_eq!(finished.to_string(), "Observers: 1\n  \"done\"\nDenials: 0");
    assert_eq!(fs::read_to_string(&config).unwrap(), CONFIG);
}

#[test]
fn preview_preserves_redacted_config_diagnostics() {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("hooks.toml");
    let invalid_toml = "[[hooks]]\nid = \"private-source\n";
    fs::write(&config, invalid_toml).unwrap();

    let error = preview(&config, &Event::TaskFinished).unwrap_err();
    assert!(matches!(
        error,
        HooksCheckError::Config {
            location: Some((2, _)),
            source: HookConfigError::Toml { .. },
            ..
        }
    ));
    assert!(!error.to_string().contains("private-source"));
    assert_eq!(error.to_string(), check(&config).err().unwrap().to_string());
}

#[test]
fn preview_rejects_oversized_config_before_parsing() {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("hooks.toml");
    fs::write(&config, vec![b' '; crate::local_toml::MAX_BYTES + 1]).unwrap();

    let error = preview(&config, &Event::TaskFinished).unwrap_err();
    assert!(matches!(
        error,
        HooksCheckError::Read { ref source, .. }
            if source.kind() == io::ErrorKind::InvalidData
    ));
    assert!(error.to_string().contains("1 MiB limit"));
}
