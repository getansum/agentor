use agentor_storage::{SessionId, SessionStore, StorageError};

#[test]
fn automatic_titles_survive_settings_but_not_manual_rename()
-> Result<(), Box<dyn std::error::Error>> {
    let dir = tempfile::tempdir()?;
    let db = dir.path().join("sessions.db");
    let mut store = SessionStore::open(&db)?;
    let mut session = store.register_session("w", None)?;
    assert!(store.suggest_title(&session.id, "Первая задача")?);
    store.update_session("w", &mut session, false)?;
    assert_eq!(session.title, "Первая задача");
    assert!(store.suggest_title(&session.id, "Вторая задача")?);
    session.title = "Default".into();
    store.rename_session("w", &mut session)?;
    drop(store);
    let mut store = SessionStore::open(&db)?;
    let session = store.register_session("w", None)?;
    assert!(!store.suggest_title(&session.id, "Снова")?);
    assert_eq!(session.title, "Default");
    let named = store.create_session("w", "Untitled", None)?;
    assert!(!store.suggest_title(&named.id, "Снова")?);
    let mut fresh = store.create_session("w", "", None)?;
    assert!(store.suggest_title(&fresh.id, "Новая")?);
    fresh.title = "Новая".into();
    store.rename_session("w", &mut fresh)?;
    assert!(!store.suggest_title(&fresh.id, "Снова")?);
    Ok(())
}

#[test]
fn blank_titles_do_not_erase_or_pin_automatic_names() -> Result<(), Box<dyn std::error::Error>> {
    let dir = tempfile::tempdir()?;
    let db = dir.path().join("sessions.db");
    let mut catalog = SessionStore::open(&db)?;
    let runtime = SessionStore::open(&db)?;
    let blank = " \t\r\n\u{2003}";
    let mut entry = catalog.create_session("w", blank, None)?;
    assert_eq!(entry.title, "Untitled");
    let stamp = catalog.catalog_stamp()?;
    assert!(!runtime.suggest_title(&entry.id, blank)?);
    assert_eq!(catalog.catalog_stamp()?, stamp);

    entry.title = blank.into();
    assert!(matches!(
        catalog.rename_session("w", &mut entry),
        Err(StorageError::BlankSessionTitle)
    ));
    assert!(matches!(
        catalog.update_session("w", &mut entry, true),
        Err(StorageError::BlankSessionTitle)
    ));
    assert_eq!(catalog.catalog_stamp()?, stamp);
    assert!(runtime.suggest_title(&entry.id, "\u{2003} First goal \t")?);
    assert_ne!(catalog.catalog_stamp()?, stamp);
    assert_eq!(catalog.catalog("w")?[0].title, "First goal");

    // The UI still holds the pre-suggestion entry. A deliberate rename wins.
    entry.title = "  My session \u{2003}".into();
    catalog.rename_session("w", &mut entry)?;
    assert_eq!(entry.title, "My session");
    assert!(!runtime.suggest_title(&entry.id, "Second goal")?);
    assert_eq!(catalog.catalog("w")?[0].title, "My session");
    Ok(())
}

#[test]
fn blank_ids_and_legacy_titles_have_a_display_fallback() -> Result<(), Box<dyn std::error::Error>> {
    let dir = tempfile::tempdir()?;
    let db = dir.path().join("sessions.db");
    let mut catalog = SessionStore::open(&db)?;
    let id = SessionId::new(" \t\u{2003}")?;
    let entry = catalog.register_session("w", Some(&id))?;
    assert_eq!(entry.id, id);
    assert_eq!(entry.title, "Untitled");

    let named = catalog.create_session("w", "  Manual title  ", None)?;
    assert_eq!(named.title, "Manual title");
    assert!(!catalog.suggest_title(&named.id, "Goal")?);
    // Simulate a blank manual title stored by an old client.
    rusqlite::Connection::open(&db)?.execute(
        "UPDATE session_catalog SET title=?1 WHERE id=?2",
        ["\t\u{2003}", named.id.as_str()],
    )?;
    let mut legacy = catalog.catalog("w")?.pop().unwrap();
    assert_eq!(legacy.title, "Untitled");
    catalog.update_session("w", &mut legacy, true)?;
    assert_eq!(legacy.title, "Untitled");
    assert!(!catalog.suggest_title(&legacy.id, "Goal")?);
    Ok(())
}
