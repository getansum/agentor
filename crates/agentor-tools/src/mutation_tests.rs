use std::fs;
use std::io;
use std::path::Path;
use std::sync::Barrier;
use std::thread;

use agentor_hooks::{
    HookAction, HookDefinition, HookId, HookRegistry, Observation, ProjectPath, WriteScope,
};

use crate::tests::workspace;
use crate::{LineEdit, MutationError, Replacement, Workspace, WriteMode};

#[test]
fn edit_preserves_untouched_bytes_and_uses_one_snapshot() {
    let (directory, workspace) = workspace(&[("file", "\u{feff}é\r\nA\r\nB\nC".as_bytes())]);
    let snapshot = workspace.read_for_edit("file").unwrap();
    assert_eq!(snapshot.text(), "\u{feff}é\r\nA\r\nB\nC");
    workspace
        .edit(
            "file",
            &snapshot,
            &[
                Replacement {
                    old: "B\n",
                    new: "D\n",
                },
                Replacement {
                    old: "A\r\n",
                    new: "B\n",
                },
            ],
        )
        .unwrap();
    assert_eq!(
        fs::read_to_string(directory.path().join("file")).unwrap(),
        "\u{feff}é\r\nB\nD\nC"
    );
}

#[test]
fn invalid_batch_does_not_publish_any_replacements() {
    let (directory, workspace) = workspace(&[("file", b"abc\naaa\nabc")]);
    let snapshot = workspace.read_for_edit("file").unwrap();
    let first = Replacement {
        old: "c\na",
        new: "X",
    };
    let errors = [
        ("", MutationError::EmptyMatch { index: 1 }),
        ("missing", MutationError::MatchNotFound { index: 1 }),
        (
            "abc",
            MutationError::AmbiguousMatch {
                index: 1,
                lines: [1, 3],
            },
        ),
        (
            "aa",
            MutationError::AmbiguousMatch {
                index: 1,
                lines: [2, 2],
            },
        ),
        ("aaa", MutationError::OverlappingMatch { index: 1 }),
    ];
    for (old, expected) in errors {
        let error = workspace
            .edit("file", &snapshot, &[first, Replacement { old, new: "Y" }])
            .unwrap_err();
        assert_eq!(error.to_string(), expected.to_string());
        assert_eq!(
            fs::read(directory.path().join("file")).unwrap(),
            snapshot.text().as_bytes()
        );
    }
}

#[test]
fn write_creates_without_replacing_any_existing_entry() {
    let (directory, workspace) = workspace(&[("src/original", b"keep")]);
    workspace
        .write("src/new", "created", WriteMode::default())
        .unwrap();
    for path in ["src", "src/original", "src/new"] {
        assert!(matches!(
            workspace.write(path, "replace", WriteMode::Create),
            Err(MutationError::AlreadyExists)
        ));
    }
    assert!(
        workspace
            .write("missing/new", "text", WriteMode::Create)
            .is_err()
    );
    assert_eq!(
        fs::read(directory.path().join("src/new")).unwrap(),
        b"created"
    );
    assert_eq!(
        fs::read(directory.path().join("src/original")).unwrap(),
        b"keep"
    );
    assert_eq!(
        fs::read_dir(directory.path().join("src")).unwrap().count(),
        2
    );
}

#[test]
fn before_write_denies_create_and_edit_at_the_publication_target() {
    let (directory, workspace) = workspace(&[("protected/file", b"original")]);
    let workspace = workspace.with_write_hooks(protect_directory());
    #[cfg(feature = "builtin")]
    {
        assert!(matches!(
            workspace.create_with_parents(Path::new("protected/missing/file"), "text".into()),
            Err(MutationError::BeforeWriteDenied { .. })
        ));
        assert!(!directory.path().join("protected/missing").exists());
    }
    let snapshot = workspace.read_for_edit("protected/file").unwrap();

    let denied_create = workspace
        .write("./protected/new", "created", WriteMode::Create)
        .unwrap_err();
    assert!(matches!(
        &denied_create,
        MutationError::BeforeWriteDenied { path } if path == Path::new("protected/new")
    ));
    assert!(denied_create.to_string().contains("before_write_denied"));
    assert!(!denied_create.to_string().contains("private TOML reason"));
    assert!(!format!("{denied_create:?}").contains("private TOML reason"));

    let file = directory.path().join("protected/file");
    let denied_edit = workspace.clone().edit(
        &file,
        &snapshot,
        &[Replacement {
            old: "original",
            new: "changed",
        }],
    );
    assert!(matches!(
        denied_edit,
        Err(MutationError::BeforeWriteDenied { path }) if path == Path::new("protected/file")
    ));
    assert_eq!(fs::read(&file).unwrap(), b"original");
    assert_eq!(
        fs::read_dir(directory.path().join("protected"))
            .unwrap()
            .count(),
        1
    );

    workspace
        .write("protected-sibling", "allowed", WriteMode::Create)
        .unwrap();
    assert_eq!(
        fs::read(directory.path().join("protected-sibling")).unwrap(),
        b"allowed"
    );
}

#[test]
fn before_write_preserves_path_and_snapshot_checks_and_skips_verified_no_ops() {
    let (directory, workspace) = workspace(&[("protected/file", b"original")]);
    let workspace = workspace.with_write_hooks(protect_directory());
    let snapshot = workspace.read_for_edit("protected/file").unwrap();

    assert!(matches!(
        workspace.write("protected/file", "created", WriteMode::Create),
        Err(MutationError::AlreadyExists)
    ));
    assert!(matches!(
        workspace.write("protected/../outside", "created", WriteMode::Create),
        Err(MutationError::Io(error)) if error.kind() == io::ErrorKind::PermissionDenied
    ));
    workspace
        .write(
            "protected/file",
            snapshot.text(),
            WriteMode::Replace(&snapshot),
        )
        .unwrap();
    fs::write(directory.path().join("protected/file"), b"newer").unwrap();
    for text in [snapshot.text(), "changed"] {
        assert!(matches!(
            workspace.write("protected/file", text, WriteMode::Replace(&snapshot)),
            Err(MutationError::StaleRead)
        ));
    }
    assert_eq!(
        fs::read(directory.path().join("protected/file")).unwrap(),
        b"newer"
    );
}

#[cfg(any(unix, windows))]
#[test]
fn before_write_uses_the_canonical_parent_through_a_directory_link() {
    let (directory, workspace) = workspace(&[("protected/file", b"original")]);
    let workspace = workspace.with_write_hooks(protect_directory());
    let target = directory.path().join("protected");
    let alias = directory.path().join("alias");
    #[cfg(unix)]
    let result = std::os::unix::fs::symlink(&target, &alias);
    #[cfg(windows)]
    let result = std::os::windows::fs::symlink_dir(&target, &alias);
    #[cfg(windows)]
    if result
        .as_ref()
        .is_err_and(|error| error.raw_os_error() == Some(1314))
    {
        return; // Без Developer Mode требуются привилегии создания симлинков.
    }
    result.unwrap();

    assert!(matches!(
        workspace.write("alias/new", "created", WriteMode::Create),
        Err(MutationError::BeforeWriteDenied { path }) if path == Path::new("protected/new")
    ));
    #[cfg(feature = "builtin")]
    {
        assert!(matches!(
            workspace.create_with_parents(Path::new("alias/new/file"), "text".into()),
            Err(MutationError::BeforeWriteDenied { .. })
        ));
        assert!(!target.join("new").exists());
    }
    let snapshot = workspace.read_for_edit("alias/file").unwrap();
    assert!(matches!(
        workspace.write("alias/file", "changed", WriteMode::Replace(&snapshot)),
        Err(MutationError::BeforeWriteDenied { path }) if path == Path::new("protected/file")
    ));
    assert!(!target.join("new").exists());
    assert_eq!(fs::read(target.join("file")).unwrap(), b"original");
}

fn protect_directory() -> HookRegistry {
    HookRegistry::new([
        HookDefinition {
            id: HookId::new("protect-directory").unwrap(),
            priority: 0,
            action: HookAction::DenyWrite {
                scope: WriteScope::Under(ProjectPath::new("protected").unwrap()),
                reason: "private TOML reason".into(),
            },
        },
        HookDefinition {
            id: HookId::new("observe-all-writes").unwrap(),
            priority: 0,
            action: HookAction::Observe(Observation::BeforeWrite(WriteScope::Any)),
        },
    ])
    .unwrap()
}

#[test]
fn strict_mode_rejects_changes_outside_the_match_and_deleted_targets() {
    let (directory, workspace) = workspace(&[("file", b"one\ntwo"), ("other", b"one\ntwo")]);
    let snapshot = workspace.read_for_edit("file").unwrap();
    let file = directory.path().join("file");
    let changes = [Replacement {
        old: "one",
        new: "new",
    }];
    assert!(matches!(
        workspace.write("other", "new", WriteMode::Replace(&snapshot)),
        Err(MutationError::StaleRead)
    ));
    fs::write(&file, b"one\nsix").unwrap();
    assert!(matches!(
        workspace.edit("file", &snapshot, &changes),
        Err(MutationError::StaleRead)
    ));
    assert!(matches!(
        workspace.write("file", snapshot.text(), WriteMode::Replace(&snapshot)),
        Err(MutationError::StaleRead)
    ));
    assert_eq!(fs::read(&file).unwrap(), b"one\nsix");
    fs::remove_file(&file).unwrap();
    assert!(matches!(
        workspace.edit("file", &snapshot, &changes),
        Err(MutationError::StaleRead)
    ));
    assert!(!file.exists());
    assert_eq!(fs::read_dir(directory.path()).unwrap().count(), 1);
}

#[test]
fn hashline_replacements_use_labels_of_the_captured_version() {
    let base = "\u{feff}é\r\nrepeat\r\nanchor\r\nrepeat\r\nlast";
    let (directory, workspace) = workspace(&[("file", base.as_bytes())]);
    let path = Path::new("file");
    let file = directory.path().join("file");
    let mut captured = workspace.capture_edit_file(path).unwrap();
    let page = captured.page(1, 5, 0, 10, 4096).unwrap();
    let second = page.lines[1].label.to_string();
    let fourth = page.lines[3].label.to_string();
    let changes = [
        LineEdit {
            first: &second,
            last: &second,
            new: "updated\r\n",
        },
        LineEdit {
            first: &fourth,
            last: &fourth,
            new: "",
        },
    ];
    let edit = workspace
        .edit_file_lines(path, &mut captured, &changes)
        .unwrap();
    assert_eq!(edit.path, Path::new("file"));
    assert_eq!(
        fs::read_to_string(&file).unwrap(),
        "\u{feff}é\r\nupdated\r\nanchor\r\nlast"
    );

    // A label is bound to the version it was issued from: the labels of the
    // original bytes do not address the edited file.
    let edited = fs::read_to_string(&file).unwrap();
    let mut current = workspace.capture_edit_file(path).unwrap();
    assert!(matches!(
        workspace.edit_file_lines(path, &mut current, &changes[..1]),
        Err(MutationError::Io(error)) if error.kind() == io::ErrorKind::InvalidInput
    ));
    assert_eq!(fs::read_to_string(&file).unwrap(), edited);
    fs::write(&file, base.as_bytes()).unwrap();

    // A file changed after the capture is not published.
    let mut captured = workspace.capture_edit_file(path).unwrap();
    let page = captured.page(1, 5, 0, 10, 4096).unwrap();
    let label = page.lines[0].label.to_string();
    fs::write(&file, b"external\n").unwrap();
    assert!(matches!(
        workspace.edit_file_lines(
            path,
            &mut captured,
            &[LineEdit {
                first: &label,
                last: &label,
                new: "x\n"
            }]
        ),
        Err(MutationError::StaleRead)
    ));
    assert_eq!(fs::read(&file).unwrap(), b"external\n");
}

#[test]
fn confirmed_replacement_restores_exact_history_bytes_only_if_current_bytes_match() {
    let previous = "\u{feff}é\r\nsecond\nlast";
    let expected = "updated\r\n";
    let (directory, workspace) = workspace(&[("file", expected.as_bytes())]);
    let file = directory.path().join("file");
    let snapshot = workspace.read_for_edit("file").unwrap();
    assert_eq!(snapshot.text().as_bytes(), expected.as_bytes());

    fs::write(&file, b"updated\n").unwrap();
    assert!(matches!(
        workspace.write_confirmed("file", previous.to_owned(), WriteMode::Replace(&snapshot)),
        Err(MutationError::StaleRead)
    ));
    assert_eq!(fs::read(&file).unwrap(), b"updated\n");

    fs::write(&file, expected.as_bytes()).unwrap();
    let snapshot = workspace.read_for_edit("file").unwrap();
    assert_eq!(snapshot.text().as_bytes(), expected.as_bytes());
    let (path, text) = workspace
        .write_confirmed("file", previous.to_owned(), WriteMode::Replace(&snapshot))
        .unwrap()
        .into_parts();
    assert_eq!(path, std::path::Path::new("file"));
    assert_eq!(text.as_bytes(), previous.as_bytes());
    assert_eq!(fs::read(&file).unwrap(), previous.as_bytes());
}

#[test]
fn independent_workspaces_cannot_both_commit_against_one_version() {
    let (directory, workspace) = workspace(&[("file", b"original")]);
    let second = Workspace::new(directory.path()).unwrap();
    let gate = Barrier::new(2);
    thread::scope(|scope| {
        let handles = [(workspace, "first"), (second, "second")].map(|(workspace, text)| {
            let gate = &gate;
            scope.spawn(move || {
                let snapshot = workspace.read_for_edit("file").unwrap();
                gate.wait();
                (
                    text,
                    workspace.write("file", text, WriteMode::Replace(&snapshot)),
                )
            })
        });
        let results = handles.map(|handle| handle.join().unwrap());
        assert_eq!(
            results.iter().filter(|(_, result)| result.is_ok()).count(),
            1
        );
        assert_eq!(
            results
                .iter()
                .filter(|(_, result)| matches!(result, Err(MutationError::StaleRead)))
                .count(),
            1
        );
        let (written, _) = results.iter().find(|(_, result)| result.is_ok()).unwrap();
        assert_eq!(
            fs::read_to_string(directory.path().join("file")).unwrap(),
            *written
        );
    });
}

#[test]
fn concurrent_creates_publish_only_one_file() {
    let (directory, workspace) = workspace(&[]);
    let gate = Barrier::new(2);
    let target = directory.path().join("new");
    thread::scope(|scope| {
        let handles = ["first", "second"].map(|text| {
            let (gate, workspace, target) = (&gate, &workspace, &target);
            scope.spawn(move || {
                gate.wait();
                (text, workspace.write(target, text, WriteMode::Create))
            })
        });
        let [(first, first_result), (second, second_result)] =
            handles.map(|handle| handle.join().unwrap());
        let written = match (first_result, second_result) {
            (Ok(()), Err(MutationError::AlreadyExists)) => first,
            (Err(MutationError::AlreadyExists), Ok(())) => second,
            other => panic!("unexpected results: {other:?}"),
        };
        assert_eq!(fs::read_to_string(&target).unwrap(), written);
        assert_eq!(fs::read_dir(directory.path()).unwrap().count(), 1);
    });
}

#[test]
fn mutations_require_utf8_text_and_an_in_workspace_target() {
    let (directory, workspace) = workspace(&[
        ("with-nul", b"a\x00"),
        ("invalid", b"\xff"),
        ("file", b"text"),
    ]);
    for path in ["with-nul", "invalid"] {
        assert!(
            matches!(workspace.read_for_edit(path), Err(MutationError::Io(error)) if error.kind() == io::ErrorKind::InvalidData)
        );
    }
    let snapshot = workspace.read_for_edit("file").unwrap();
    let (outside, _) = super::tests::workspace(&[]);
    for path in [outside.path().join("file"), "../file".into()] {
        assert!(
            matches!(workspace.write(path, "text", WriteMode::Create), Err(MutationError::Io(error)) if error.kind() == io::ErrorKind::PermissionDenied)
        );
    }
    assert!(
        matches!(workspace.write("file", "bad\0text", WriteMode::Replace(&snapshot)), Err(MutationError::Io(error)) if error.kind() == io::ErrorKind::InvalidData)
    );
    assert_eq!(fs::read(directory.path().join("file")).unwrap(), b"text");
    assert!(!outside.path().join("file").exists());
}

#[cfg(windows)]
#[test]
fn windows_writes_reject_device_names_and_alternate_streams() {
    let (directory, workspace) = workspace(&[("file", b"base")]);
    for path in ["NUL.txt", "COM¹.txt", "file:stream", "file.", "file "] {
        assert!(
            matches!(workspace.write(path, "new", WriteMode::Create), Err(MutationError::Io(error)) if error.kind() == io::ErrorKind::InvalidInput)
        );
    }
    assert_eq!(fs::read(directory.path().join("file")).unwrap(), b"base");
    assert_eq!(fs::read_dir(directory.path()).unwrap().count(), 1);
}

#[cfg(any(unix, windows))]
#[test]
fn mutations_do_not_follow_final_links_or_external_parent_links() {
    let (directory, workspace) = workspace(&[("file", b"text"), ("target", b"text")]);
    let (outside, _) = super::tests::workspace(&[]);
    let snapshot = workspace.read_for_edit("file").unwrap();
    let file = directory.path().join("file");
    let target = directory.path().join("target");
    fs::remove_file(&file).unwrap();
    #[cfg(unix)]
    let result = std::os::unix::fs::symlink(&target, &file);
    #[cfg(windows)]
    let result = std::os::windows::fs::symlink_file(&target, &file);
    #[cfg(windows)]
    if result
        .as_ref()
        .is_err_and(|error| error.raw_os_error() == Some(1314))
    {
        return; // Без Developer Mode требуются привилегии создания симлинков.
    }
    result.unwrap();
    assert!(workspace.read_for_edit("file").is_err());
    assert!(matches!(
        workspace.write("file", "new", WriteMode::Replace(&snapshot)),
        Err(MutationError::StaleRead)
    ));
    fs::remove_file(&target).unwrap();
    assert!(matches!(
        workspace.write("file", "new", WriteMode::Create),
        Err(MutationError::AlreadyExists)
    ));
    let parent = directory.path().join("external");
    #[cfg(unix)]
    std::os::unix::fs::symlink(outside.path(), parent).unwrap();
    #[cfg(windows)]
    std::os::windows::fs::symlink_dir(outside.path(), parent).unwrap();
    assert!(
        matches!(workspace.write("external/file", "new", WriteMode::Create), Err(MutationError::Io(error)) if error.kind() == io::ErrorKind::PermissionDenied)
    );
    assert!(!outside.path().join("file").exists());
    assert!(fs::symlink_metadata(file).unwrap().is_symlink());
}

#[cfg(unix)]
#[test]
fn replacing_a_file_preserves_unix_access_bits() {
    use std::os::unix::fs::PermissionsExt;

    let (directory, workspace) = workspace(&[("file", b"old")]);
    let file = directory.path().join("file");
    fs::set_permissions(&file, fs::Permissions::from_mode(0o751)).unwrap();
    let snapshot = workspace.read_for_edit("file").unwrap();
    workspace
        .write("file", "new", WriteMode::Replace(&snapshot))
        .unwrap();
    assert_eq!(
        fs::metadata(&file).unwrap().permissions().mode() & 0o777,
        0o751
    );
}
