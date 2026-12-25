//! Настройки проекта в среде: ревизии, квитанции и целостность записи.

use agentor_storage::{
    EnvironmentError, EnvironmentRoot, EnvironmentStore, ProjectId, SettingInitiator, SettingWrite,
};

type TestResult = Result<(), Box<dyn std::error::Error>>;

const KEY: &str = "conversation.default_model";

struct Fixture {
    root: EnvironmentRoot,
    store: EnvironmentStore,
    p: ProjectId,
    q: ProjectId,
    _directory: tempfile::TempDir,
}

fn fixture() -> Result<Fixture, Box<dyn std::error::Error>> {
    let directory = tempfile::tempdir()?;
    let root = EnvironmentRoot::at(directory.path().join("environment"));
    let mut store = root.initialize()?;
    let (p, q) = (ProjectId::new("p")?, ProjectId::new("q")?);
    store.create_project(p.clone(), "P", 1)?;
    store.create_project(q.clone(), "Q", 1)?;
    Ok(Fixture {
        root,
        store,
        p,
        q,
        _directory: directory,
    })
}

fn write<'a>(operation: &'a str, value: Option<&'a str>, expected: u64) -> SettingWrite<'a> {
    SettingWrite {
        operation,
        value,
        expected_revision: expected,
        initiator: SettingInitiator::Operator,
        confirmed_by: "cli",
        activation: "new_conversation",
        at_ms: 7,
        reverts: None,
    }
}

#[test]
fn a_value_belongs_to_its_project_and_survives_reopening() -> TestResult {
    let mut f = fixture()?;
    assert_eq!(f.store.project_setting(&f.p, KEY)?.revision, 0);
    f.store
        .change_project_setting(&f.p, KEY, write("one", Some("a/y"), 0))?;
    drop(f.store);
    let store = f.root.open()?;
    let stored = store.project_setting(&f.p, KEY)?;
    assert_eq!((stored.value.as_deref(), stored.revision), (Some("a/y"), 1));
    assert_eq!(store.project_setting(&f.q, KEY)?, Default::default());
    Ok(())
}

#[test]
fn a_reset_keeps_the_revision_growing() -> TestResult {
    let mut f = fixture()?;
    f.store
        .change_project_setting(&f.p, KEY, write("one", Some("a/y"), 0))?;
    let reset = f
        .store
        .change_project_setting(&f.p, KEY, write("two", None, 1))?;
    assert_eq!(
        (reset.before.as_deref(), reset.after.as_deref()),
        (Some("a/y"), None)
    );
    let stored = f.store.project_setting(&f.p, KEY)?;
    assert_eq!((stored.value, stored.revision), (None, 2));
    // A decision made before "set, then reset" does not become current again.
    assert!(matches!(
        f.store
            .change_project_setting(&f.p, KEY, write("late", Some("a/z"), 0)),
        Err(EnvironmentError::SettingConflict {
            expected: 0,
            found: 2
        })
    ));
    Ok(())
}

#[test]
fn a_repeated_operation_returns_the_first_receipt() -> TestResult {
    let mut f = fixture()?;
    let first = f
        .store
        .change_project_setting(&f.p, KEY, write("one", Some("a/y"), 0))?;
    f.store
        .change_project_setting(&f.p, KEY, write("two", Some("a/z"), 1))?;
    // Repeated after a later change: the receipt, not a second write.
    let again = f
        .store
        .change_project_setting(&f.p, KEY, write("one", Some("a/y"), 0))?;
    assert_eq!(first, again);
    assert_eq!(
        f.store.project_setting(&f.p, KEY)?.value.as_deref(),
        Some("a/z")
    );
    for (project, value) in [(&f.p, Some("a/other")), (&f.q, Some("a/y"))] {
        assert!(matches!(
            f.store
                .change_project_setting(project, KEY, write("one", value, 2)),
            Err(EnvironmentError::OperationConflict { .. })
        ));
    }
    Ok(())
}

#[test]
fn two_clients_cannot_overwrite_each_other() -> TestResult {
    let mut f = fixture()?;
    let mut other = f.root.open()?;
    let seen = other.project_setting(&f.p, KEY)?.revision;
    f.store
        .change_project_setting(&f.p, KEY, write("one", Some("a/y"), 0))?;
    assert!(matches!(
        other.change_project_setting(&f.p, KEY, write("two", Some("a/z"), seen)),
        Err(EnvironmentError::SettingConflict { .. })
    ));
    assert_eq!(
        other.project_setting(&f.p, KEY)?.value.as_deref(),
        Some("a/y")
    );
    Ok(())
}

#[test]
fn history_is_paged_and_notices_carry_no_value() -> TestResult {
    let mut f = fixture()?;
    f.store
        .change_project_setting(&f.p, KEY, write("one", Some("a/y"), 0))?;
    f.store
        .change_project_setting(&f.q, KEY, write("else", Some("a/q"), 0))?;
    f.store.change_project_setting(
        &f.p,
        KEY,
        SettingWrite {
            initiator: SettingInitiator::Model,
            reverts: Some("one"),
            ..write("two", None, 1)
        },
    )?;
    let page = f.store.project_setting_changes(&f.p, KEY, None, 1)?;
    assert_eq!(page.len(), 1);
    assert_eq!(page[0].operation, "two");
    assert_eq!(page[0].initiator, SettingInitiator::Model);
    assert_eq!(page[0].reverts.as_deref(), Some("one"));
    let rest = f
        .store
        .project_setting_changes(&f.p, KEY, Some(page[0].revision), 10)?;
    assert_eq!(rest.len(), 1);
    assert_eq!(rest[0].operation, "one");

    let notices = f.store.setting_notices_since(0, 10)?;
    assert_eq!(
        notices
            .iter()
            .map(|notice| (notice.project.as_str(), notice.revision))
            .collect::<Vec<_>>(),
        [("p", 1), ("q", 1), ("p", 2)]
    );
    assert_eq!(
        f.store
            .setting_notices_since(notices[1].cursor, 10)?
            .as_slice(),
        &notices[2..]
    );
    Ok(())
}

/// The value, the receipt and the notice are one write: a failure of a later
/// part leaves none of them.
#[test]
fn a_failure_after_the_value_rolls_everything_back() -> TestResult {
    for table in ["setting_changes", "environment_changes"] {
        let mut f = fixture()?;
        f.store
            .change_project_setting(&f.p, KEY, write("one", Some("a/y"), 0))?;
        rusqlite::Connection::open(f.root.as_path().join("environment.sqlite3"))?.execute_batch(
            &format!(
                "CREATE TRIGGER broken BEFORE INSERT ON {table}
                 BEGIN SELECT raise(ABORT, 'broken'); END;"
            ),
        )?;
        assert!(
            f.store
                .change_project_setting(&f.p, KEY, write("two", Some("a/z"), 1))
                .is_err()
        );
        let stored = f.store.project_setting(&f.p, KEY)?;
        assert_eq!((stored.value.as_deref(), stored.revision), (Some("a/y"), 1));
        assert_eq!(f.store.project_setting_change(&f.p, KEY, "two")?, None);
        assert_eq!(f.store.setting_notices_since(0, 10)?.len(), 1, "{table}");
    }
    Ok(())
}

/// An environment created before the settings gets the tables on opening.
#[test]
fn an_earlier_environment_gains_the_tables() -> TestResult {
    let f = fixture()?;
    drop(f.store);
    rusqlite::Connection::open(f.root.as_path().join("environment.sqlite3"))?.execute_batch(
        "DROP TABLE setting_changes; DROP TABLE settings; DROP TABLE environment_changes;",
    )?;
    let mut store = f.root.open()?;
    store.change_project_setting(&f.p, KEY, write("one", Some("a/y"), 0))?;
    assert_eq!(store.project_setting(&f.p, KEY)?.revision, 1);
    Ok(())
}

#[test]
fn an_unknown_project_is_refused() -> TestResult {
    let mut f = fixture()?;
    assert!(matches!(
        f.store.change_project_setting(
            &ProjectId::new("missing")?,
            KEY,
            write("one", Some("a/y"), 0)
        ),
        Err(EnvironmentError::UnknownProject { .. })
    ));
    Ok(())
}
