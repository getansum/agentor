use agentor_storage::SessionStore;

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
