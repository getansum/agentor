#![allow(clippy::unwrap_used)]

use std::fs;
use std::io::{ErrorKind, Write};
use std::path::Path;
use std::sync::Barrier;
use std::thread;

use agentor_hooks::{HookAction, HookDefinition, HookId, HookRegistry, ProjectPath, WriteScope};
use agentor_tools::{
    MutationError, SnapshotPlanPublicationError, SnapshotPublicationError,
    SnapshotPublicationPreflightError, Workspace, preflight_snapshot_publication,
};
use agentor_workspace::{
    SnapshotChange, SnapshotDifference, SnapshotEntry, SnapshotPath, SnapshotPlan,
    SnapshotTransition,
};

#[test]
fn publishes_one_preflight_modify_and_returns_exact_history() {
    let directory = tempfile::tempdir().unwrap();
    let workspace = Workspace::new(directory.path()).unwrap();
    let before = b"\xef\xbb\xbfa\r\nb";
    let after = "\u{feff}é\r\n".as_bytes();
    fs::create_dir(directory.path().join("dir")).unwrap();
    fs::write(directory.path().join("dir/file"), before).unwrap();
    fs::write(directory.path().join("other"), b"old").unwrap();
    let plan = |file: &[u8], other: &[u8]| {
        SnapshotPlan::new([("dir/file", file), ("other", other)].map(|(path, bytes)| {
            SnapshotEntry {
                path: SnapshotPath::new(path).unwrap(),
                change: SnapshotChange::Contents(bytes.to_vec()),
            }
        }))
        .unwrap()
    };
    let base = plan(before, b"old");
    let proposed = plan(after, b"new");
    let differences = base.preflight_strict_transfer(&proposed, &base).unwrap();
    assert_eq!(differences.len(), 2);
    let (path, previous, published) = workspace
        .publish_snapshot_modify(differences[0], before.len())
        .unwrap()
        .into_parts();
    assert_eq!(path, Path::new("dir/file"));
    assert_eq!(previous.as_bytes(), before);
    assert_eq!(published.as_bytes(), after);
    assert_eq!(fs::read(directory.path().join(path)).unwrap(), after);
    assert_eq!(fs::read(directory.path().join("other")).unwrap(), b"old");
    assert!(matches!(
        workspace.publish_snapshot_modify(differences[0], before.len()),
        Err(SnapshotPublicationError::Mutation(MutationError::StaleRead))
    ));
}

#[test]
fn publishes_entire_preflight_and_returns_exact_versions() {
    let directory = tempfile::tempdir().unwrap();
    let workspace = Workspace::new(directory.path()).unwrap();
    let before = [b"\xef\xbb\xbfline\r\n".as_slice(), b"old"];
    let after = ["\u{feff}é\r\n".as_bytes(), b""];
    let paths = ["a", "b"];
    let plan = |versions: [&[u8]; 2]| {
        SnapshotPlan::new(
            paths
                .into_iter()
                .zip(versions)
                .map(|(path, bytes)| SnapshotEntry {
                    path: SnapshotPath::new(path).unwrap(),
                    change: SnapshotChange::Contents(bytes.to_vec()),
                }),
        )
        .unwrap()
    };
    for (path, bytes) in paths.into_iter().zip(before) {
        fs::write(directory.path().join(path), bytes).unwrap();
    }
    let base = plan(before);
    let proposed = plan(after);
    let pending = base.preflight_strict_transfer(&proposed, &base).unwrap();
    let confirmed = workspace.publish_snapshot_plan(&pending, 9).unwrap();
    assert_eq!(confirmed.len(), paths.len());
    for (index, edit) in confirmed.into_iter().enumerate() {
        let (path, previous, published) = edit.into_parts();
        assert_eq!(path, Path::new(paths[index]));
        assert_eq!(previous.as_bytes(), before[index]);
        assert_eq!(published.as_bytes(), after[index]);
        assert_eq!(fs::read(directory.path().join(path)).unwrap(), after[index]);
    }
    let pending = base
        .preflight_strict_transfer(&proposed, &proposed)
        .unwrap();
    assert!(
        workspace
            .publish_snapshot_plan(&pending, 9)
            .unwrap()
            .is_empty()
    );
}

#[test]
fn plan_stops_at_a_before_write_denial_with_only_the_confirmed_prefix() {
    let directory = tempfile::tempdir().unwrap();
    for path in ["first", "protected", "third"] {
        fs::write(directory.path().join(path), b"old").unwrap();
    }
    let registry = HookRegistry::new([HookDefinition {
        id: HookId::new("protect-file").unwrap(),
        priority: 0,
        action: HookAction::DenyWrite {
            scope: WriteScope::Under(ProjectPath::new("protected").unwrap()),
            reason: "private reason".into(),
        },
    }])
    .unwrap();
    let workspace = Workspace::new(directory.path())
        .unwrap()
        .with_write_hooks(registry);
    let paths = ["first", "protected", "third"].map(|path| SnapshotPath::new(path).unwrap());
    let plan = paths.each_ref().map(|path| SnapshotDifference {
        path,
        transition: SnapshotTransition::Modify {
            before: b"old",
            after: b"new",
        },
    });

    let error = workspace.publish_snapshot_plan(&plan, 3).unwrap_err();
    let SnapshotPlanPublicationError::Publication {
        confirmed,
        path,
        reason:
            SnapshotPublicationError::Mutation(MutationError::BeforeWriteDenied { path: target }),
    } = error
    else {
        panic!("expected a write denial, got {error:?}");
    };
    assert_eq!(path, paths[1]);
    assert_eq!(target, path.as_path());
    assert_eq!(confirmed.len(), 1);
    assert_eq!(fs::read(directory.path().join("first")).unwrap(), b"new");
    for unchanged in ["protected", "third"] {
        assert_eq!(fs::read(directory.path().join(unchanged)).unwrap(), b"old");
    }
}

#[test]
fn rejects_invalid_later_changes_and_duplicates_without_writing() {
    let directory = tempfile::tempdir().unwrap();
    let workspace = Workspace::new(directory.path()).unwrap();
    let first = SnapshotPath::new("first").unwrap();
    let later = SnapshotPath::new("later").unwrap();
    for path in [&first, &later] {
        fs::write(directory.path().join(path.as_path()), b"old").unwrap();
    }
    use SnapshotPublicationError::{InvalidText, TooLarge, Unchanged, UnsupportedTransition};
    use SnapshotTransition::{Create, Delete, Modify};
    for transition in [
        Create { after: b"new" },
        Delete { before: b"old" },
        Modify {
            before: b"old",
            after: b"old",
        },
        Modify {
            before: b"\xff",
            after: b"new",
        },
        Modify {
            before: b"old",
            after: b"a\0b",
        },
        Modify {
            before: b"long",
            after: b"new",
        },
        Modify {
            before: b"old",
            after: b"long",
        },
    ] {
        let plan = [
            modification(&first),
            SnapshotDifference {
                path: &later,
                transition,
            },
        ];
        let error = workspace.publish_snapshot_plan(&plan, 3).unwrap_err();
        let SnapshotPlanPublicationError::InvalidChange { path, reason } = error else {
            panic!("expected pre-publication rejection, got {error:?}");
        };
        assert_eq!(path, later);
        assert!(match transition {
            Create { .. } | Delete { .. } => matches!(reason, UnsupportedTransition),
            Modify {
                before: b"old",
                after: b"old",
            } => matches!(reason, Unchanged),
            Modify {
                before: b"long", ..
            }
            | Modify { after: b"long", .. } => {
                matches!(reason, TooLarge { max_bytes: 3 })
            }
            Modify { .. } => matches!(reason, InvalidText(_)),
        });
        for path in [&first, &later] {
            assert_eq!(
                fs::read(directory.path().join(path.as_path())).unwrap(),
                b"old"
            );
        }
    }
    let duplicate = [
        modification(&first),
        modification(&later),
        modification(&first),
    ];
    assert!(matches!(
        workspace.publish_snapshot_plan(&duplicate, 3),
        Err(SnapshotPlanPublicationError::DuplicatePath { path }) if path == first
    ));
    for path in [&first, &later] {
        assert_eq!(
            fs::read(directory.path().join(path.as_path())).unwrap(),
            b"old"
        );
    }
}

#[test]
fn distinguishes_case_aliases_from_distinct_files_on_the_target_filesystem() {
    let directory = tempfile::tempdir().unwrap();
    let workspace = Workspace::new(directory.path()).unwrap();
    let paths = ["prefix", "Report.txt", "report.txt"].map(|path| SnapshotPath::new(path).unwrap());
    for path in &paths[..2] {
        fs::write(directory.path().join(path.as_path()), b"old").unwrap();
    }
    let separate_files = match fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(directory.path().join(paths[2].as_path()))
    {
        Ok(mut file) => {
            file.write_all(b"old").unwrap();
            true
        }
        Err(error) if error.kind() == ErrorKind::AlreadyExists => false,
        Err(error) => panic!("could not probe case sensitivity: {error}"),
    };

    let result = workspace.publish_snapshot_plan(&paths.each_ref().map(modification), 3);
    let expected = if separate_files {
        assert_eq!(result.unwrap().len(), 3);
        b"new"
    } else {
        assert!(matches!(
            result,
            Err(SnapshotPlanPublicationError::AliasedTarget { first, second })
                if first == paths[1] && second == paths[2]
        ));
        b"old"
    };
    for path in paths {
        assert_eq!(
            fs::read(directory.path().join(path.as_path())).unwrap(),
            expected
        );
    }
}

#[test]
fn returns_confirmed_prefix_on_missing_target() {
    let directory = tempfile::tempdir().unwrap();
    let workspace = Workspace::new(directory.path()).unwrap();
    let paths = ["first", "missing/file", "last"].map(|path| SnapshotPath::new(path).unwrap());
    for path in [&paths[0], &paths[2]] {
        fs::write(directory.path().join(path.as_path()), b"old").unwrap();
    }

    let result = workspace.publish_snapshot_plan(&paths.each_ref().map(modification), 3);
    let Err(SnapshotPlanPublicationError::Publication {
        confirmed,
        path,
        reason,
    }) = result
    else {
        panic!("expected publication failure, got {result:?}");
    };
    assert_eq!(path, paths[1]);
    assert!(matches!(
        reason,
        SnapshotPublicationError::Mutation(MutationError::StaleRead)
    ));
    assert_eq!(confirmed.len(), 1);
    let (written, before, after) = confirmed.into_iter().next().unwrap().into_parts();
    assert_eq!(written, paths[0].as_path());
    assert_eq!((before.as_str(), after.as_str()), ("old", "new"));
    assert_eq!(
        fs::read(directory.path().join(paths[0].as_path())).unwrap(),
        b"new"
    );
    assert!(!directory.path().join(paths[1].as_path()).exists());
    assert_eq!(
        fs::read(directory.path().join(paths[2].as_path())).unwrap(),
        b"old"
    );
}

#[cfg(any(unix, windows))]
#[test]
fn handles_distinct_hard_link_names_according_to_the_platform_identity_check() {
    let directory = tempfile::tempdir().unwrap();
    let workspace = Workspace::new(directory.path()).unwrap();
    let paths = ["first", "second"].map(|path| SnapshotPath::new(path).unwrap());
    fs::write(directory.path().join("first"), b"old").unwrap();
    fs::hard_link(
        directory.path().join("first"),
        directory.path().join("second"),
    )
    .unwrap();

    let result = workspace.publish_snapshot_plan(&paths.each_ref().map(modification), 3);
    let expected = if cfg!(unix) {
        assert!(matches!(
            result,
            Err(SnapshotPlanPublicationError::AliasedTarget { first, second })
                if first == paths[0] && second == paths[1]
        ));
        b"old"
    } else {
        assert_eq!(result.unwrap().len(), 2);
        b"new"
    };
    for path in paths {
        assert_eq!(
            fs::read(directory.path().join(path.as_path())).unwrap(),
            expected
        );
    }
}

#[test]
fn returns_only_confirmed_prefix_in_input_order_on_stale_target() {
    let directory = tempfile::tempdir().unwrap();
    let workspace = Workspace::new(directory.path()).unwrap();
    let paths = ["z", "c", "b", "a"].map(|path| SnapshotPath::new(path).unwrap());
    for (path, bytes) in paths.iter().zip([b"old", b"old", b"out", b"old"]) {
        fs::write(directory.path().join(path.as_path()), bytes).unwrap();
    }
    let plan = paths.each_ref().map(modification);
    let error = workspace.publish_snapshot_plan(&plan, 3).unwrap_err();
    let SnapshotPlanPublicationError::Publication {
        confirmed,
        path,
        reason,
    } = error
    else {
        panic!("expected publication failure, got {error:?}");
    };
    assert_eq!(path, paths[2]);
    assert!(matches!(
        reason,
        SnapshotPublicationError::Mutation(MutationError::StaleRead)
    ));
    assert_eq!(confirmed.len(), 2);
    for (edit, path) in confirmed.into_iter().zip(&paths) {
        let (written_path, before, after) = edit.into_parts();
        assert_eq!(written_path, path.as_path());
        assert_eq!(before, "old");
        assert_eq!(after, "new");
    }
    for (path, bytes) in paths.iter().zip([b"new", b"new", b"out", b"old"]) {
        assert_eq!(
            fs::read(directory.path().join(path.as_path())).unwrap(),
            bytes
        );
    }
}

#[test]
fn concurrent_publications_cannot_both_replace_the_same_version() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    let file = root.join("file");
    fs::write(&file, b"old").unwrap();
    let path = SnapshotPath::new("file").unwrap();
    let barrier = Barrier::new(2);
    let results = thread::scope(|scope| {
        let publishers = [b"one", b"two"].map(|after| {
            let path = &path;
            let barrier = &barrier;
            scope.spawn(move || {
                let workspace = Workspace::new(root).unwrap();
                let difference = SnapshotDifference {
                    path,
                    transition: SnapshotTransition::Modify {
                        before: b"old",
                        after,
                    },
                };
                barrier.wait();
                workspace.publish_snapshot_modify(difference, 3)
            })
        });
        publishers.map(|publisher| publisher.join().unwrap())
    });
    let committed = match results {
        [
            Ok(edit),
            Err(SnapshotPublicationError::Mutation(MutationError::StaleRead)),
        ]
        | [
            Err(SnapshotPublicationError::Mutation(MutationError::StaleRead)),
            Ok(edit),
        ] => edit,
        other => panic!("expected one publication and one stale read, got {other:?}"),
    };
    let (_, before, after) = committed.into_parts();
    assert_eq!(before, "old");
    assert_eq!(fs::read(file).unwrap(), after.as_bytes());
}

#[test]
fn preflight_distinguishes_unsupported_changes_without_a_workspace() {
    use SnapshotPublicationPreflightError::{Create, Delete, InvalidModify};

    let path = SnapshotPath::new("file").unwrap();
    let check = |transition| {
        preflight_snapshot_publication(
            &[SnapshotDifference {
                path: &path,
                transition,
            }],
            3,
        )
    };
    assert!(
        matches!(check(SnapshotTransition::Create { after: b"new" }), Err(Create { path: rejected }) if rejected == path)
    );
    assert!(
        matches!(check(SnapshotTransition::Delete { before: b"old" }), Err(Delete { path: rejected }) if rejected == path)
    );
    assert!(matches!(
        check(SnapshotTransition::Modify { before: b"old", after: b"\xff" }),
        Err(InvalidModify { path: rejected, reason: SnapshotPublicationError::InvalidText(_) }) if rejected == path
    ));
    assert!(
        check(SnapshotTransition::Modify {
            before: b"old",
            after: b"new"
        })
        .is_ok()
    );
}

#[test]
fn refuses_unsupported_transitions_binary_and_oversized_versions() {
    let directory = tempfile::tempdir().unwrap();
    let workspace = Workspace::new(directory.path()).unwrap();
    let file = directory.path().join("file");
    fs::write(&file, b"old").unwrap();
    let path = SnapshotPath::new("file").unwrap();
    let publish = |transition| {
        workspace.publish_snapshot_modify(
            SnapshotDifference {
                path: &path,
                transition,
            },
            3,
        )
    };

    for transition in [
        SnapshotTransition::Create { after: b"new" },
        SnapshotTransition::Delete { before: b"old" },
    ] {
        assert!(matches!(
            publish(transition),
            Err(SnapshotPublicationError::UnsupportedTransition)
        ));
    }
    assert!(matches!(
        publish(SnapshotTransition::Modify {
            before: b"old",
            after: b"old"
        }),
        Err(SnapshotPublicationError::Unchanged)
    ));
    for (before, after) in [(b"\xff".as_slice(), b"new".as_slice()), (b"old", b"a\0b")] {
        assert!(matches!(
            publish(SnapshotTransition::Modify { before, after }),
            Err(SnapshotPublicationError::InvalidText(_))
        ));
    }
    for (before, after) in [(b"long".as_slice(), b"new".as_slice()), (b"old", b"long")] {
        assert!(matches!(
            publish(SnapshotTransition::Modify { before, after }),
            Err(SnapshotPublicationError::TooLarge { max_bytes: 3 })
        ));
    }
    assert_eq!(fs::read(&file).unwrap(), b"old");

    fs::write(&file, b"long").unwrap();
    assert!(
        matches!(publish(SnapshotTransition::Modify { before: b"old", after: b"new" }), Err(SnapshotPublicationError::Mutation(MutationError::Io(error))) if error.kind() == std::io::ErrorKind::InvalidData)
    );
    assert_eq!(fs::read(&file).unwrap(), b"long");
}

#[test]
fn refuses_missing_nonregular_and_stale_targets() {
    let directory = tempfile::tempdir().unwrap();
    let workspace = Workspace::new(directory.path()).unwrap();
    let path = SnapshotPath::new("file").unwrap();
    let file = directory.path().join(path.as_path());
    let change = modification(&path);
    assert!(matches!(
        workspace.publish_snapshot_modify(change, 4),
        Err(SnapshotPublicationError::Mutation(MutationError::StaleRead))
    ));
    assert!(!file.exists());

    fs::create_dir(&file).unwrap();
    assert!(workspace.publish_snapshot_modify(change, 4).is_err());
    fs::remove_dir(&file).unwrap();

    fs::write(&file, b"old\n").unwrap();
    assert!(matches!(
        workspace.publish_snapshot_modify(change, 4),
        Err(SnapshotPublicationError::Mutation(MutationError::StaleRead))
    ));
    assert_eq!(fs::read(&file).unwrap(), b"old\n");
}

#[test]
fn refuses_git_metadata_even_as_workspace_root() {
    let directory = tempfile::tempdir().unwrap();
    let metadata = directory.path().join(".GiT");
    let file = metadata.join("file");
    fs::create_dir(&metadata).unwrap();
    fs::write(&file, b"old").unwrap();
    assert!(SnapshotPath::new(".GiT/file").is_err());
    let workspace = Workspace::new(&metadata).unwrap();
    assert!(
        workspace
            .publish_snapshot_modify(modification(&SnapshotPath::new("file").unwrap()), 3)
            .is_err()
    );
    assert_eq!(fs::read(file).unwrap(), b"old");
}

#[cfg(any(unix, windows))]
#[test]
fn refuses_final_links_and_internal_parent_links_even_with_matching_bytes() {
    let directory = tempfile::tempdir().unwrap();
    let workspace = Workspace::new(directory.path()).unwrap();
    let target = directory.path().join("target");
    let file = target.join("file");
    let final_link = directory.path().join("final_link");
    let parent_link = directory.path().join("parent_link");
    fs::create_dir(&target).unwrap();
    fs::write(&file, b"old").unwrap();

    #[cfg(unix)]
    let result = std::os::unix::fs::symlink(&file, &final_link);
    #[cfg(windows)]
    let result = std::os::windows::fs::symlink_file(&file, &final_link);
    #[cfg(windows)]
    if result
        .as_ref()
        .is_err_and(|error| error.raw_os_error() == Some(1314))
    {
        return; // Без Developer Mode для создания символьных ссылок нужны привилегии.
    }
    result.unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(&target, &parent_link).unwrap();
    #[cfg(windows)]
    std::os::windows::fs::symlink_dir(&target, &parent_link).unwrap();

    for path in ["final_link", "parent_link/file"] {
        let path = SnapshotPath::new(path).unwrap();
        assert!(matches!(
            workspace.publish_snapshot_modify(modification(&path), 3),
            Err(SnapshotPublicationError::Mutation(MutationError::StaleRead))
        ));
    }
    assert_eq!(fs::read(file).unwrap(), b"old");
    assert!(fs::symlink_metadata(final_link).unwrap().is_symlink());
}

fn modification(path: &SnapshotPath) -> SnapshotDifference<'_> {
    SnapshotDifference {
        path,
        transition: SnapshotTransition::Modify {
            before: b"old",
            after: b"new",
        },
    }
}
