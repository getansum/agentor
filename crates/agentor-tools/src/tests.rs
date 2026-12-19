use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use tempfile::TempDir;

use super::*;

pub(crate) fn workspace(files: &[(&str, &[u8])]) -> (TempDir, Workspace) {
    let directory = tempfile::tempdir().unwrap();
    for (path, content) in files {
        let path = directory.path().join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, content).unwrap();
    }
    let workspace = Workspace::new(directory.path()).unwrap();
    (directory, workspace)
}

#[test]
fn private_state_is_not_advertised_by_directory_reads() {
    let (_directory, workspace) =
        workspace(&[(".agentor/local/db", b""), (".agentor/config.toml", b"")]);
    let page = workspace
        .read_directory(Path::new(".agentor"), None)
        .unwrap()
        .unwrap();
    assert_eq!(page.entries.len(), 1);
    assert_eq!(page.entries[0].0, "config.toml");
    assert!(
        workspace
            .read_directory(Path::new(".agentor/local"), None)
            .is_err()
    );
}

#[test]
fn read_returns_inclusive_range_and_next_line() {
    let (_directory, workspace) = workspace(&[("notes", b"first\r\n\r\nthird\nfourth")]);
    let options = ReadOptions {
        start_line: Some(2),
        end_line: Some(3),
        ..ReadOptions::default()
    };
    let result = workspace.read("notes", options).unwrap();
    let lines: Vec<_> = result
        .lines
        .iter()
        .map(|line| (line.number, line.text.as_str()))
        .collect();
    assert_eq!(lines, [(2, ""), (3, "third")]);
    assert_eq!(result.next_line, Some(4));

    let result = workspace
        .read(
            "notes",
            ReadOptions {
                start_line: Some(4),
                ..ReadOptions::default()
            },
        )
        .unwrap();
    assert_eq!(result.lines[0].text, "fourth");
    assert_eq!(result.next_line, None);
    assert!(
        workspace
            .read(
                "notes",
                ReadOptions {
                    start_line: Some(9),
                    ..ReadOptions::default()
                }
            )
            .unwrap()
            .lines
            .is_empty()
    );
}

#[test]
fn read_validates_input_and_limits_output_at_character_boundaries() {
    let (_directory, workspace) =
        workspace(&[("notes", "áé\nnext".as_bytes()), ("binary", b"\x00")]);
    let result = workspace
        .read(
            "notes",
            ReadOptions {
                limits: OutputLimits {
                    max_items: 10,
                    max_bytes: 3,
                },
                ..ReadOptions::default()
            },
        )
        .unwrap();
    assert_eq!(result.lines[0].text, "á");
    assert!(result.lines[0].truncated);
    assert_eq!(result.next_line, Some(2));
    let result = workspace
        .read(
            "notes",
            ReadOptions {
                limits: OutputLimits {
                    max_items: 1,
                    max_bytes: 100,
                },
                ..ReadOptions::default()
            },
        )
        .unwrap();
    assert_eq!(result.lines.len(), 1);
    assert_eq!(result.next_line, Some(2));
    assert_eq!(
        workspace
            .read(
                "notes",
                ReadOptions {
                    start_line: Some(0),
                    ..ReadOptions::default()
                }
            )
            .unwrap_err()
            .kind(),
        io::ErrorKind::InvalidInput
    );
    assert_eq!(
        workspace
            .read("binary", ReadOptions::default())
            .unwrap_err()
            .kind(),
        io::ErrorKind::InvalidData
    );
}

#[test]
fn read_limits_a_large_line_and_preserves_pagination() {
    let long = format!("á{}\r\n\r\nnext", "🦀".repeat(32_768));
    let (_directory, workspace) = workspace(&[("long", long.as_bytes())]);
    let mut options = ReadOptions {
        limits: OutputLimits {
            max_items: 10,
            max_bytes: 3,
        },
        ..ReadOptions::default()
    };
    let result = workspace.read("long", options).unwrap();
    assert_eq!(
        result.lines,
        [TextLine {
            number: 1,
            text: "á".into(),
            byte_offset: 0,
            truncated: true,
        }],
    );
    assert_eq!(result.next_line, Some(2));

    options.start_line = Some(2);
    options.limits.max_bytes = 0;
    let result = workspace.read("long", options).unwrap();
    assert_eq!(
        result.lines,
        [TextLine {
            number: 2,
            text: String::new(),
            byte_offset: 0,
            truncated: false,
        }],
    );
    assert_eq!(result.next_line, Some(3));
}

#[test]
fn read_validates_the_hidden_tail_even_with_zero_budget_and_skips_unrequested_lines() {
    let mut invalid = vec![b'a'; 128 * 1024];
    invalid.extend_from_slice(b"\xff");
    let expected = str::from_utf8(&invalid).unwrap_err().to_string();
    let mut binary = invalid.clone();
    binary.extend_from_slice(b"\0\r\nnext");
    let (_directory, workspace) = workspace(&[("invalid", &invalid), ("binary", &binary)]);
    let options = ReadOptions {
        limits: OutputLimits {
            max_items: 10,
            max_bytes: 0,
        },
        ..ReadOptions::default()
    };
    for (path, message) in [
        ("invalid", expected.as_str()),
        ("binary", "binary file (NUL byte)"),
    ] {
        let error = workspace.read(path, options).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert_eq!(error.to_string(), message);
    }
    let result = workspace
        .read(
            "binary",
            ReadOptions {
                start_line: Some(2),
                ..ReadOptions::default()
            },
        )
        .unwrap();
    assert_eq!(result.lines[0].text, "next");
    assert_eq!(result.next_line, None);
}

#[test]
fn glob_honors_nested_gitignore_and_search_scope_without_git() {
    let (_directory, workspace) = workspace(&[
        (".gitignore", b"/src/root.txt\n*.log\n"),
        ("src/.gitignore", b"!keep.log\n/nested.txt\n"),
        ("src/root.txt", b""),
        ("src/nested.txt", b""),
        ("src/keep.log", b""),
        ("src/sub/z.txt", b""),
        ("src/a.txt", b""),
        ("other/outside.txt", b""),
    ]);
    let options = SearchOptions {
        directory: "src".into(),
        ..SearchOptions::default()
    };
    let result = workspace.glob("**/*.{txt,log}", options.clone()).unwrap();
    assert_eq!(
        result.items,
        ["src/a.txt", "src/keep.log", "src/sub/z.txt"].map(PathBuf::from)
    );
    assert!(!result.truncated);
    let result = workspace.glob("*.txt", options.clone()).unwrap();
    assert_eq!(
        result.items,
        ["src/a.txt", "src/sub/z.txt"].map(PathBuf::from)
    );
    let result = workspace.glob("./*.txt", options).unwrap();
    assert_eq!(result.items, [PathBuf::from("src/a.txt")]);
    let result = workspace
        .glob(
            "**/*.txt",
            SearchOptions {
                limits: OutputLimits {
                    max_items: 100,
                    max_bytes: 1,
                },
                ..SearchOptions::default()
            },
        )
        .unwrap();
    assert!(result.items.is_empty());
    assert!(result.truncated);
}

#[test]
fn grep_basename_filters_are_recursive_but_paths_are_scoped() {
    let (_directory, workspace) = workspace(&[
        ("src/a.rs", b"needle"),
        ("src/sub/b.rs", b"needle"),
        ("src/sub/a.rs", b"needle"),
    ]);
    let result = workspace
        .grep(
            "needle",
            GrepOptions {
                include: vec!["*.rs".into()],
                exclude: vec!["a.rs".into()],
                ..GrepOptions::default()
            },
        )
        .unwrap();
    assert_eq!(result.items.len(), 1);
    assert_eq!(result.items[0].path, Path::new("src/sub/b.rs"));
    let result = workspace
        .glob("src/*.rs", SearchOptions::default())
        .unwrap();
    assert_eq!(result.items, [PathBuf::from("src/a.rs")]);
}

#[test]
fn grep_file_scope_preserves_ignore_and_workspace_boundaries() {
    let (outside, _) = workspace(&[("outside.rs", b"hit")]);
    let (_inside, workspace) = workspace(&[
        (".gitignore", b"ignored.rs\n"),
        ("src/ignored.rs", b"hit"),
        ("src/visible.rs", b"hit"),
        (".git/config", b"hit"),
        (".agentor/local/db", b"hit"),
    ]);
    let options = |path: PathBuf| GrepOptions {
        search: SearchOptions {
            directory: path,
            ..SearchOptions::default()
        },
        ..GrepOptions::default()
    };
    for path in ["src/ignored.rs", ".git/config"] {
        assert!(
            workspace
                .grep("hit", options(path.into()))
                .unwrap()
                .items
                .is_empty()
        );
    }
    assert_eq!(
        workspace
            .grep("hit", options(".agentor/local/db".into()))
            .unwrap_err()
            .kind(),
        io::ErrorKind::PermissionDenied
    );
    assert_eq!(
        workspace
            .grep("hit", options(outside.path().join("outside.rs")))
            .unwrap_err()
            .kind(),
        io::ErrorKind::PermissionDenied
    );
    assert_eq!(
        workspace
            .grep("hit", options("src/missing.rs".into()))
            .unwrap_err()
            .kind(),
        io::ErrorKind::NotFound
    );
    assert_eq!(
        workspace
            .glob(
                "*",
                SearchOptions {
                    directory: "src/visible.rs".into(),
                    ..SearchOptions::default()
                }
            )
            .unwrap_err()
            .kind(),
        io::ErrorKind::NotADirectory
    );
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink("src/visible.rs", workspace.root().join("link.rs")).unwrap();
        assert!(workspace.grep("hit", options("link.rs".into())).is_err());
    }
}

#[test]
fn grep_supports_patterns_filters_and_merged_context() {
    let (_directory, workspace) = workspace(&[
        (".gitignore", b"ignored.txt\n"),
        ("ignored.txt", b"a.b"),
        ("source.txt", b"before\nA.B\nshared\na.b\nafter\nlast"),
        ("other.md", b"a.b"),
    ]);
    let result = workspace
        .grep(
            "a.b",
            GrepOptions {
                include: vec!["**/*.txt".into()],
                literal: true,
                case_insensitive: true,
                context: 1,
                ..GrepOptions::default()
            },
        )
        .unwrap();
    assert!(!result.truncated);
    assert!(
        result
            .items
            .iter()
            .all(|item| item.path == Path::new("source.txt"))
    );
    let lines: Vec<_> = result
        .items
        .iter()
        .map(|item| (item.line.number, item.matched))
        .collect();
    assert_eq!(
        lines,
        [(1, false), (2, true), (3, false), (4, true), (5, false)]
    );
    let result = workspace.grep("^a.b$", GrepOptions::default()).unwrap();
    assert_eq!(result.items.len(), 2);
    assert_eq!(
        workspace
            .grep("(", GrepOptions::default())
            .unwrap_err()
            .kind(),
        io::ErrorKind::InvalidInput
    );
}

#[test]
fn grep_snips_long_lines_and_distinguishes_empty_from_limited() {
    let long = format!("{}hit\nhit", "ä".repeat(200_000));
    let (_directory, workspace) = workspace(&[("file", long.as_bytes())]);
    let options = GrepOptions {
        search: SearchOptions {
            limits: OutputLimits {
                max_items: 1,
                max_bytes: 7,
            },
            ..SearchOptions::default()
        },
        ..GrepOptions::default()
    };
    let result = workspace.grep("hit", options.clone()).unwrap();
    assert_eq!(result.items.len(), 1);
    assert_eq!(result.items[0].line.text, "hit");
    assert_eq!(result.items[0].line.byte_offset, 400_000);
    assert!(result.truncated);
    let result = workspace.grep("missing", options).unwrap();
    assert!(result.items.is_empty());
    assert!(!result.truncated);
}

#[test]
fn grep_keeps_the_match_when_it_crosses_the_byte_limit() {
    let (_directory, workspace) = workspace(&[("file", b"beforehit")]);
    let result = workspace
        .grep(
            "hit",
            GrepOptions {
                search: SearchOptions {
                    limits: OutputLimits {
                        max_items: 10,
                        max_bytes: 12,
                    },
                    ..SearchOptions::default()
                },
                ..GrepOptions::default()
            },
        )
        .unwrap();
    assert_eq!(result.items[0].line.text, "hit");
    assert_eq!(result.items[0].line.byte_offset, 6);
    assert!(result.truncated);
}

#[test]
fn search_reports_invalid_gitignore_separately_from_empty_results() {
    let (_directory, workspace) = workspace(&[(".gitignore", b"dangling\\\n")]);
    assert!(workspace.glob("*.txt", SearchOptions::default()).is_err());
}

#[test]
fn workspace_rejects_external_paths() {
    let (outside, _) = workspace(&[("outside", b"secret")]);
    let (inside, workspace) = workspace(&[("inside", b"allowed")]);
    assert!(
        workspace
            .read(inside.path().join("inside"), ReadOptions::default())
            .is_ok()
    );
    for path in [outside.path().join("outside"), PathBuf::from("../outside")] {
        assert_eq!(
            workspace
                .read(path, ReadOptions::default())
                .unwrap_err()
                .kind(),
            io::ErrorKind::PermissionDenied
        );
    }
    assert_eq!(
        workspace
            .glob(
                "**",
                SearchOptions {
                    directory: outside.path().to_path_buf(),
                    ..SearchOptions::default()
                }
            )
            .unwrap_err()
            .kind(),
        io::ErrorKind::PermissionDenied
    );
}

#[test]
fn search_does_not_follow_links_outside_workspace() {
    let (outside, _) = workspace(&[("external.txt", b"secret"), ("rules", b"*.txt")]);
    let (inside, workspace) = workspace(&[("local.txt", b"allowed")]);
    let link = inside.path().join("link");
    #[cfg(unix)]
    let created = std::os::unix::fs::symlink(outside.path(), &link);
    #[cfg(windows)]
    let created = std::os::windows::fs::symlink_dir(outside.path(), &link);
    #[cfg(windows)]
    if created
        .as_ref()
        .is_err_and(|error| error.raw_os_error() == Some(1314))
    {
        return; // Без Developer Mode требуются привилегии создания симлинков.
    }
    created.unwrap();
    let ignore_link = inside.path().join(".gitignore");
    #[cfg(unix)]
    std::os::unix::fs::symlink(outside.path().join("rules"), ignore_link).unwrap();
    #[cfg(windows)]
    std::os::windows::fs::symlink_file(outside.path().join("rules"), ignore_link).unwrap();
    assert_eq!(
        workspace
            .read(link.join("external.txt"), ReadOptions::default())
            .unwrap_err()
            .kind(),
        io::ErrorKind::PermissionDenied
    );
    assert_eq!(
        workspace
            .glob("**/*.txt", SearchOptions::default())
            .unwrap()
            .items,
        [PathBuf::from("local.txt")]
    );
    assert!(
        workspace
            .grep("secret", GrepOptions::default())
            .unwrap()
            .items
            .is_empty()
    );
}
