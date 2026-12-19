use agentor_storage::{
    DialoguePageStart, DialogueProjection, SessionPayload, SessionStore, StorageError,
};

#[test]
fn warm_preview_never_reprojects_and_reclassifies_after_a_save() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("test.sqlite");
    let mut writer = SessionStore::open(&path).unwrap();
    let entry = writer.create_session("test", "Conversation", None).unwrap();
    let mut payload = SessionPayload {
        version: 1,
        bytes: vec![1],
    };
    writer.save(&entry.id, &payload).unwrap();
    // An older reader's projection contains rows but no preview classification.
    writer
        .dialogue_page::<StorageError>(
            "test",
            entry.number,
            b"root",
            DialoguePageStart::Latest,
            1,
            |raw| Ok(vec![raw.bytes.clone()]),
        )
        .unwrap();
    let read =
        |store: &SessionStore,
         project: fn(&SessionPayload) -> Result<DialogueProjection, StorageError>| {
            store.preview_dialogue_page("test", entry.number, b"root", 1, |_, _| Ok(true), project)
        };
    let never = |_: &SessionPayload| panic!("a warm preview must not load or project the snapshot");
    let project = |raw: &SessionPayload| {
        Ok(DialogueProjection {
            rows: vec![raw.bytes.clone()],
            preview_eligible: Some(raw.bytes == [1]),
        })
    };
    assert!(read(&writer, project).unwrap().is_some());
    let reader = SessionStore::open(&path).unwrap();
    assert_eq!(read(&reader, never).unwrap().unwrap().rows, vec![vec![1]]);
    payload.bytes = vec![2];
    writer.save(&entry.id, &payload).unwrap();
    assert!(read(&reader, project).unwrap().is_none());
    assert!(read(&reader, never).unwrap().is_none());
}

// Storage-only timing; the fixture has no provider, runtime activation or rendering.
#[test]
#[ignore = "manual release benchmark"]
fn benchmark_dialogue_pages() {
    use std::time::Instant;

    for count in [1_000, 10_000, 100_000] {
        let directory = tempfile::tempdir().unwrap();
        let mut store = SessionStore::open(directory.path().join("bench.sqlite")).unwrap();
        let entry = store.create_session("bench", "Conversation", None).unwrap();
        let payload = SessionPayload {
            version: 1,
            bytes: vec![b'x'; count * 256],
        };
        store.save(&entry.id, &payload).unwrap();
        let start = Instant::now();
        let initial = store
            .dialogue_page::<StorageError>(
                "bench",
                entry.number,
                b"root",
                DialoguePageStart::Latest,
                128,
                |raw| {
                    Ok(raw
                        .bytes
                        .as_chunks::<256>()
                        .0
                        .iter()
                        .map(|row| row.to_vec())
                        .collect())
                },
            )
            .unwrap();
        let cold = start.elapsed();
        let mut samples = Vec::with_capacity(100);
        let cursor = initial.older.unwrap();
        for _ in 0..100 {
            let start = Instant::now();
            let page = store
                .dialogue_page::<StorageError>(
                    "bench",
                    entry.number,
                    b"root",
                    DialoguePageStart::Older(&cursor),
                    128,
                    |_| panic!("expected indexed read"),
                )
                .unwrap();
            let elapsed = start.elapsed();
            assert_eq!(page.rows.len(), 128);
            samples.push(elapsed);
        }
        samples.sort_unstable();
        eprintln!(
            "{count:>6} rows: first page with index build {cold:.2?}, indexed page p95 {:.2?}",
            samples[94]
        );
    }
}

#[test]
fn saved_dialogue_pages_reopen_without_reprojection_or_truncation() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("test.sqlite");
    let mut store = SessionStore::open(&path).unwrap();
    let entry = store.create_session("test", "Conversation", None).unwrap();
    let payload = SessionPayload {
        version: 42,
        bytes: vec![0, 1, 255],
    };
    store.save(&entry.id, &payload).unwrap();
    let expected: Vec<_> = (0..2_517u32).map(|i| i.to_le_bytes().to_vec()).collect();
    let first = store
        .dialogue_page::<StorageError>(
            "test",
            entry.number,
            b"root",
            DialoguePageStart::Latest,
            17,
            |original| {
                assert_eq!(original, &payload);
                Ok(expected.clone())
            },
        )
        .unwrap();
    assert_eq!(first.total, expected.len());
    assert_eq!(first.rows, expected[2500..]);
    let mut windows = vec![first.rows];
    let mut older = first.older;
    drop(store);
    let store = SessionStore::open(&path).unwrap();
    while let Some(cursor) = older {
        let page = store
            .dialogue_page::<StorageError>(
                "test",
                entry.number,
                b"root",
                DialoguePageStart::Older(&cursor),
                71,
                |_| panic!("indexed reads must not reproject the payload"),
            )
            .unwrap();
        assert_eq!(page.total, expected.len());
        assert!(page.rows.len() <= 71);
        windows.push(page.rows);
        older = page.older;
    }
    assert_eq!(
        windows.into_iter().rev().flatten().collect::<Vec<_>>(),
        expected
    );
    let middle = store
        .dialogue_page::<StorageError>(
            "test",
            entry.number,
            b"root",
            DialoguePageStart::Before(750),
            usize::MAX,
            |_| panic!("fresh cache hit must not reproject the payload"),
        )
        .unwrap();
    assert_eq!(middle.rows, expected[238..750]);
    assert_eq!(
        SessionStore::load_existing(&path, &entry.id).unwrap(),
        Some(payload)
    );
}

#[test]
fn saved_dialogue_cursor_is_session_bound_and_invalidated_by_canonical_cas() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("test.sqlite");
    let mut store = SessionStore::open(&path).unwrap();
    let first = store.create_session("test", "First", None).unwrap();
    let second = store.create_session("test", "Second", None).unwrap();
    let payload = SessionPayload {
        version: 1,
        bytes: vec![42],
    };
    let replacement = SessionPayload {
        version: 2,
        bytes: vec![1],
    };
    let read = |entry, binding, start| {
        store.dialogue_page::<StorageError>("test", entry, binding, start, 1, |raw| {
            Ok(vec![raw.bytes.clone(), raw.bytes.clone()])
        })
    };
    // No canonical snapshot yet.
    assert_eq!(
        read(first.number, b"root", DialoguePageStart::Latest)
            .unwrap()
            .total,
        0
    );
    let mut writer = SessionStore::open(&path).unwrap();
    writer.save(&first.id, &payload).unwrap();
    writer.save(&second.id, &payload).unwrap();
    let cursor = read(first.number, b"root", DialoguePageStart::Latest)
        .unwrap()
        .older
        .unwrap();
    read(second.number, b"root", DialoguePageStart::Latest).unwrap();
    assert!(matches!(
        read(second.number, b"root", DialoguePageStart::Older(&cursor)),
        Err(StorageError::StaleDialogueCursor)
    ));
    assert!(matches!(
        read(first.number, b"other", DialoguePageStart::Older(&cursor)),
        Err(StorageError::StaleDialogueCursor)
    ));
    assert!(
        !SessionStore::compare_and_swap_existing(&path, &first.id, &replacement, &payload).unwrap()
    );
    assert!(read(first.number, b"root", DialoguePageStart::Older(&cursor)).is_ok());
    assert!(
        SessionStore::compare_and_swap_existing(&path, &first.id, &payload, &replacement).unwrap()
    );
    assert!(matches!(
        read(first.number, b"root", DialoguePageStart::Older(&cursor)),
        Err(StorageError::StaleDialogueCursor)
    ));
    let page = read(first.number, b"root", DialoguePageStart::Latest).unwrap();
    assert_eq!(page.rows, vec![replacement.bytes]);
    let cursor = page.older.unwrap();
    writer.delete_session("test", first.number).unwrap();
    assert!(matches!(
        read(first.number, b"root", DialoguePageStart::Older(&cursor)),
        Err(StorageError::StaleDialogueCursor)
    ));
}
