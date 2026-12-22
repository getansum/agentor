//! Межпроцессное владение диалогом: захват, занятость и освобождение
//! без удаления файла блокировки (`docs/environment-storage.md`, «Два клиента»).

use agentor_storage::{
    ConversationFilter, ConversationId, ConversationScope, EnvironmentError, EnvironmentRoot,
    EnvironmentStore,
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

fn conversation(
    store: &mut EnvironmentStore,
    name: &str,
) -> Result<ConversationId, Box<dyn std::error::Error>> {
    let id = ConversationId::new(name)?;
    store.create_conversation(id.clone(), ConversationScope::System, None, 1)?;
    Ok(id)
}

#[test]
fn lock_is_exclusive_and_survives_release() -> Result<(), Box<dyn std::error::Error>> {
    let mut fixture = initialized()?;
    let id = conversation(&mut fixture.store, "c1")?;

    let first = fixture.store.acquire_conversation(&id)?;
    assert_eq!(first.conversation(), &id);

    // Тот же диалог из второго соединения занят.
    let second_store = fixture.root.open()?;
    assert!(matches!(
        second_store.acquire_conversation(&id),
        Err(EnvironmentError::ConversationBusy { .. })
    ));

    drop(first);
    let reacquired = second_store.acquire_conversation(&id)?;
    drop(reacquired);

    // Файл блокировки не удаляется при освобождении.
    assert!(
        fixture
            .root
            .as_path()
            .join("locks")
            .join("c1.lock")
            .is_file()
    );
    Ok(())
}

#[test]
fn independent_conversations_lock_independently() -> Result<(), Box<dyn std::error::Error>> {
    let mut fixture = initialized()?;
    let first = conversation(&mut fixture.store, "one")?;
    let second = conversation(&mut fixture.store, "two")?;

    let _first_lock = fixture.store.acquire_conversation(&first)?;
    let _second_lock = fixture.store.acquire_conversation(&second)?;
    assert_eq!(
        fixture.store.conversations(ConversationFilter::All)?.len(),
        2
    );
    Ok(())
}
