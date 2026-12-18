use std::fs;
use std::io;
use std::path::Path;
use std::sync::Barrier;
use std::thread;

use agentor_hooks::{
    HookAction, HookDefinition, HookId, HookRegistry, Observation, ProjectPath, WriteScope,
};

use crate::tests::workspace;
use crate::{
    AutoMergeError, Hashline, HashlineEditError, HashlineEditMode, HashlineError,
    HashlineReplacement, MergeConflict, MutationError, Replacement, Workspace, WriteMode,
};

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
fn hashline_publishes_against_the_requested_version_and_reports_history() {
    let base = "\u{feff}é\r\nrepeat\r\nanchor\nrepeat\r\nlast";
    let (directory, workspace) = workspace(&[("file", base.as_bytes())]);
    let snapshot = workspace.read_for_edit("file").unwrap();
    let reference = Hashline::new(snapshot.text())
        .lines()
        .nth(1)
        .unwrap()
        .reference;
    let changes = [HashlineReplacement {
        first: reference,
        last: reference,
        new: "updated\r\n",
    }];
    let file = directory.path().join("file");

    let (path, before, after) = workspace
        .edit_hashline_confirmed(&file, &snapshot, &changes, HashlineEditMode::Strict)
        .unwrap()
        .into_parts();
    assert_eq!(path, std::path::Path::new("file"));
    assert_eq!(before, base);
    assert_eq!(after, "\u{feff}é\r\nupdated\r\nanchor\nrepeat\r\nlast");
    assert_eq!(fs::read(&file).unwrap(), after.as_bytes());

    let current = "\u{feff}é\r\nrepeat\r\nanchor\nrepeat\r\nexternal";
    fs::write(&file, current).unwrap();
    assert!(matches!(
        workspace.edit_hashline_confirmed(&file, &snapshot, &changes, HashlineEditMode::Strict),
        Err(HashlineEditError::Mutation(MutationError::StaleRead))
    ));
    assert_eq!(fs::read(&file).unwrap(), current.as_bytes());

    let mode = HashlineEditMode::AutoMerge { max_bytes: 64 };
    let (_, before, after) = workspace
        .edit_hashline_confirmed(&file, &snapshot, &changes, mode)
        .unwrap()
        .into_parts();
    assert_eq!(before, current);
    assert_eq!(after, "\u{feff}é\r\nupdated\r\nanchor\nrepeat\r\nexternal");
    assert_eq!(fs::read(&file).unwrap(), after.as_bytes());

    let (_, before, after) = workspace
        .edit_hashline_confirmed(&file, &snapshot, &changes, mode)
        .unwrap()
        .into_parts();
    assert_eq!(before, after);
    assert_eq!(fs::read(&file).unwrap(), after.as_bytes());
}

#[test]
fn hashline_does_not_publish_on_wrong_target_stale_label_or_merge_conflict() {
    let (directory, local) = workspace(&[("file", b"base\n"), ("other", b"base\n")]);
    let (foreign_directory, foreign) = workspace(&[("file", b"base\n")]);
    let snapshot = local.read_for_edit("file").unwrap();
    let reference = Hashline::new(snapshot.text())
        .lines()
        .next()
        .unwrap()
        .reference;
    let changes = [HashlineReplacement {
        first: reference,
        last: reference,
        new: "proposed\n",
    }];

    for mode in [
        HashlineEditMode::Strict,
        HashlineEditMode::AutoMerge { max_bytes: 0 },
    ] {
        for (workspace, path) in [(&local, "other"), (&foreign, "file")] {
            assert!(matches!(
                workspace.edit_hashline_confirmed(path, &snapshot, &changes, mode),
                Err(HashlineEditError::Mutation(MutationError::StaleRead))
            ));
        }
    }
    assert_eq!(fs::read(directory.path().join("other")).unwrap(), b"base\n");
    assert_eq!(
        fs::read(foreign_directory.path().join("file")).unwrap(),
        b"base\n"
    );

    let file = directory.path().join("file");
    fs::write(&file, b"current\n").unwrap();
    let current = local.read_for_edit(&file).unwrap();
    let mode = HashlineEditMode::AutoMerge { max_bytes: 32 };
    assert!(matches!(
        local.edit_hashline_confirmed(&file, &current, &changes, mode),
        Err(HashlineEditError::Hashline(HashlineError::StaleReference {
            index: 0,
            line: 1
        }))
    ));
    assert!(matches!(
        local.edit_hashline_confirmed(&file, &snapshot, &changes, mode),
        Err(HashlineEditError::Conflict(MergeConflict))
    ));
    assert_eq!(fs::read(&file).unwrap(), b"current\n");
}

#[test]
fn auto_merge_edits_the_base_and_reports_exact_current_and_published_texts() {
    let base = "\u{feff}é\r\nchange me\r\nshared\nlast";
    let current = "\u{feff}é\r\nchange me\r\nshared\nchange me";
    let expected = "\u{feff}é\r\nupdated\r\nshared\nchange me";
    let (directory, workspace) = workspace(&[("src/file", base.as_bytes())]);
    let snapshot = workspace.read_for_edit("src/file").unwrap();
    let file = directory.path().join("src/file");
    fs::write(&file, current).unwrap();

    let (path, before, after) = workspace
        .edit_auto_merge_confirmed(
            &file,
            &snapshot,
            &[Replacement {
                old: "change me",
                new: "updated",
            }],
            current.len(),
        )
        .unwrap()
        .into_parts();

    assert_eq!(path, std::path::Path::new("src").join("file"));
    assert_eq!(before, current);
    assert_eq!(after, expected);
    assert_eq!(fs::read(&file).unwrap(), expected.as_bytes());
}

#[test]
fn auto_merge_conflict_does_not_publish() {
    let (directory, workspace) = workspace(&[("file", b"base\n")]);
    let snapshot = workspace.read_for_edit("file").unwrap();
    let file = directory.path().join("file");
    fs::write(&file, b"current\n").unwrap();

    assert!(matches!(
        workspace.edit_auto_merge_confirmed(
            "file",
            &snapshot,
            &[Replacement {
                old: "base",
                new: "proposed",
            }],
            32,
        ),
        Err(AutoMergeError::Conflict(MergeConflict))
    ));
    assert_eq!(fs::read(&file).unwrap(), b"current\n");
    assert_eq!(fs::read_dir(directory.path()).unwrap().count(), 1);
}

#[test]
fn auto_merge_checks_snapshot_binding_before_limited_capture() {
    let (directory, local) = workspace(&[("file", b"base"), ("other", b"too long")]);
    let (_foreign_directory, foreign) = workspace(&[("file", b"too long")]);
    let snapshot = local.read_for_edit("file").unwrap();
    let file = directory.path().join("file");
    fs::write(&file, b"too long").unwrap();

    for (workspace, path) in [(&local, "other"), (&foreign, "file")] {
        assert!(matches!(
            workspace.edit_auto_merge_confirmed(path, &snapshot, &[], 4),
            Err(AutoMergeError::Mutation(MutationError::StaleRead))
        ));
    }
    assert!(matches!(
        local.edit_auto_merge_confirmed("file", &snapshot, &[], 4),
        Err(AutoMergeError::Mutation(MutationError::Io(error)))
            if error.kind() == io::ErrorKind::InvalidData
    ));
    assert_eq!(fs::read(&file).unwrap(), b"too long");
}

#[test]
fn auto_merge_confirms_an_already_applied_edit_without_rewriting() {
    let (directory, workspace) = workspace(&[("file", b"base\n")]);
    let snapshot = workspace.read_for_edit("file").unwrap();
    let file = directory.path().join("file");
    fs::write(&file, b"proposed\n").unwrap();
    let original_permissions = fs::metadata(&file).unwrap().permissions();
    let mut readonly = original_permissions.clone();
    readonly.set_readonly(true);
    fs::set_permissions(&file, readonly).unwrap();

    let result = workspace.edit_auto_merge_confirmed(
        "file",
        &snapshot,
        &[Replacement {
            old: "base",
            new: "proposed",
        }],
        32,
    );
    fs::set_permissions(&file, original_permissions).unwrap();
    let (_, before, after) = result.unwrap().into_parts();
    assert_eq!(before, "proposed\n");
    assert_eq!(before, after);
    assert_eq!(fs::read(&file).unwrap(), b"proposed\n");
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
