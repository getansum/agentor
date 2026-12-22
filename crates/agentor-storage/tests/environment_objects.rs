//! Объекты среды: содержимо-адресованная запись, публикация до фиксации
//! ссылки и проверки при чтении (`docs/environment-storage.md`, «Объекты»).
use agentor_storage::{EnvironmentError, EnvironmentRoot, ObjectId};

fn root() -> Result<(tempfile::TempDir, EnvironmentRoot), Box<dyn std::error::Error>> {
    let directory = tempfile::tempdir()?;
    let root = EnvironmentRoot::at(directory.path().join("environment"));
    root.initialize()?;
    Ok((directory, root))
}

#[test]
fn object_publishes_and_reads_by_content() -> Result<(), Box<dyn std::error::Error>> {
    let (_directory, root) = root()?;
    let mut pending = root.begin_object()?;
    pending.write(b"artifact bytes")?;
    let id = pending.publish(&root)?;

    let stored = root.read_object(&id)?;
    assert_eq!(stored, b"artifact bytes");
    assert!(root.has_object(&id)?);

    // Одинаковые данные публикуются один раз и не дублируются.
    let mut again = root.begin_object()?;
    again.write(b"artifact bytes")?;
    let same = again.publish(&root)?;
    assert_eq!(same, id);
    Ok(())
}

#[test]
fn object_abort_leaves_nothing_published() -> Result<(), Box<dyn std::error::Error>> {
    let (_directory, root) = root()?;
    let mut pending = root.begin_object()?;
    pending.write(b"discarded")?;
    pending.abort()?;

    // Отменённая запись не публикует ничего:tmp/ не оставляет следов.
    let leftovers: Vec<_> = std::fs::read_dir(root.as_path().join("tmp"))?
        .filter_map(|entry| entry.ok())
        .collect();
    assert!(leftovers.is_empty());
    Ok(())
}

#[test]
fn missing_object_is_reported_explicitly() -> Result<(), Box<dyn std::error::Error>> {
    let (_directory, root) = root()?;
    let id = ObjectId::from_blake3(&blake3::hash(b"never published"));
    match root.read_object(&id) {
        Err(EnvironmentError::ObjectMissing { id: missing }) => assert_eq!(missing, id),
        other => panic!("expected ObjectMissing, got {other:?}"),
    }
    Ok(())
}

#[test]
fn corrupted_object_is_detected_on_read() -> Result<(), Box<dyn std::error::Error>> {
    let (_directory, root) = root()?;
    let mut pending = root.begin_object()?;
    pending.write(b"real content")?;
    let id = pending.publish(&root)?;
    let path = root.object_path(&id);
    std::fs::write(&path, b"tampered")?;

    match root.read_object(&id) {
        Err(EnvironmentError::ObjectCorrupt { .. }) => {}
        other => panic!("expected ObjectCorrupt, got {other:?}"),
    }
    Ok(())
}

#[test]
fn mismatched_publish_keeps_the_existing_object() -> Result<(), Box<dyn std::error::Error>> {
    let (_directory, root) = root()?;
    let mut pending = root.begin_object()?;
    pending.write(b"first")?;
    let id = pending.publish(&root)?;

    // Подменяем содержимое под тем же ID: публикация других байтов должна
    // сохранить содержимое и сообщить о расхождении.
    let path = root.object_path(&id);
    std::fs::write(&path, b"other bytes")?;

    let mut pending = root.begin_object()?;
    pending.write(b"first")?;
    // Проверка читает существующий файл: байты не соответствуют ID, это
    // повреждение объекта, и запись не выполняется в любом случае.
    match pending.publish(&root) {
        Err(EnvironmentError::ObjectCorrupt { .. }) => {}
        other => panic!("expected ObjectCorrupt, got {other:?}"),
    }
    let stored = std::fs::read(&path)?;
    assert_eq!(stored, b"other bytes");
    Ok(())
}

#[test]
fn object_id_parse_rejects_non_hex() -> Result<(), Box<dyn std::error::Error>> {
    let (_directory, root) = root()?;
    assert!(ObjectId::parse("ZZ").is_err());
    assert!(ObjectId::parse("0".repeat(63)).is_err());
    assert!(ObjectId::parse("0".repeat(65)).is_err());
    let id = ObjectId::parse("0".repeat(64))?;
    let path = root.object_path(&id);
    assert!(path.starts_with(root.as_path().join("objects")));
    assert!(!path.to_string_lossy().contains(".."));
    Ok(())
}
