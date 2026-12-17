use agentor_storage::{SessionId, SessionStore};

#[test]
fn records_pending_and_finished_attempts_in_order() -> Result<(), Box<dyn std::error::Error>> {
    let directory = tempfile::tempdir()?;
    let path = directory.path().join("sessions.db");
    drop(SessionStore::open(&path)?);
    let session = SessionId::new("owner")?;
    assert!(SessionStore::catalog_existing(&path, ".")?.is_empty());
    assert!(SessionStore::external_actions_existing(&path, &session, b"workspace")?.is_empty());

    let first = SessionStore::begin_external_action(&path, &session, b"workspace", b"intent-1")?;
    let second = SessionStore::begin_external_action(&path, &session, b"workspace", b"intent-2")?;
    second.finish(b"result-2")?;
    drop(first);
    let records = SessionStore::external_actions_existing(&path, &session, b"workspace")?;
    let [first, second] = records.as_slice() else {
        panic!("expected two action attempts")
    };
    assert!(first.id < second.id);
    assert_eq!(first.intent, b"intent-1");
    assert_eq!(first.outcome, None);
    assert_eq!(second.intent, b"intent-2");
    assert_eq!(second.outcome.as_deref(), Some(b"result-2".as_slice()));
    assert!(
        SessionStore::external_actions_existing(&path, &session, b"another workspace")?.is_empty()
    );
    Ok(())
}
