use std::fs;
use std::io::ErrorKind;

use agentor_tools::{OutputLimits, ReadOptions, Workspace};

#[tokio::test]
async fn preserves_order_duplicates_and_individual_read_errors() {
    let directory = tempfile::tempdir().unwrap();
    fs::write(directory.path().join("first.txt"), "one\r\nsecond\r\nlast").unwrap();
    fs::write(directory.path().join("last.txt"), "one\nthird\n").unwrap();
    fs::write(directory.path().join("binary.txt"), b"one\n\0").unwrap();
    let workspace = Workspace::new(directory.path()).unwrap();
    let options = ReadOptions {
        start_line: Some(2),
        limits: OutputLimits {
            max_items: 1,
            max_bytes: 3,
        },
        ..ReadOptions::default()
    };

    let results = workspace
        .read_batch(
            &[
                "first.txt",
                "missing.txt",
                "binary.txt",
                "../outside.txt",
                "last.txt",
                "first.txt",
            ],
            options,
        )
        .await
        .unwrap();

    assert_eq!(results.len(), 6);
    let first = workspace.read("first.txt", options).unwrap();
    let last = workspace.read("last.txt", options).unwrap();
    assert_eq!(results[0].as_ref().unwrap(), &first);
    assert_eq!(results[1].as_ref().unwrap_err().kind(), ErrorKind::NotFound);
    assert_eq!(
        results[2].as_ref().unwrap_err().kind(),
        ErrorKind::InvalidData
    );
    assert_eq!(
        results[3].as_ref().unwrap_err().kind(),
        ErrorKind::PermissionDenied
    );
    assert_eq!(results[4].as_ref().unwrap(), &last);
    assert_eq!(results[5].as_ref().unwrap(), &first);
}

#[tokio::test]
async fn accepts_empty_and_maximum_batches_and_rejects_oversized_batches() {
    let directory = tempfile::tempdir().unwrap();
    let workspace = Workspace::new(directory.path()).unwrap();
    let options = ReadOptions::default();

    assert!(
        workspace
            .read_batch(&[] as &[&str], options)
            .await
            .unwrap()
            .is_empty()
    );
    let paths = ["missing.txt"; Workspace::MAX_READ_BATCH_SIZE + 1];
    let results = workspace
        .read_batch(&paths[..Workspace::MAX_READ_BATCH_SIZE], options)
        .await
        .unwrap();
    assert_eq!(results.len(), Workspace::MAX_READ_BATCH_SIZE);
    assert!(
        results
            .into_iter()
            .all(|result| result.unwrap_err().kind() == ErrorKind::NotFound)
    );
    assert_eq!(
        workspace
            .read_batch(&paths, options)
            .await
            .unwrap_err()
            .kind(),
        ErrorKind::InvalidInput
    );
}
