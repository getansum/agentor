use std::{
    fs, io,
    path::Path,
    process::{Command, Output},
};

use serde_json::{Value, json};
#[path = "support/binary.rs"]
mod binary;

#[test]
fn trust_status_does_not_create_a_missing_database() -> io::Result<()> {
    let workspace = tempfile::tempdir()?;
    let database = workspace.path().join("workspace trust.sqlite3");

    assert_trust_status(workspace.path(), &database, "undecided")?;
    assert!(!database.exists());
    Ok(())
}

#[test]
fn trust_set_requires_confirmation_to_create_or_replace_a_decision() -> io::Result<()> {
    let workspace = tempfile::tempdir()?;
    let root = workspace.path();
    let database = root.join("workspace trust.sqlite3");

    assert_confirmation_required(root, &database, "trusted")?;
    assert!(!database.exists());

    set_trust(root, &database, "trusted")?;
    assert_trust_status(root, &database, "trusted")?;

    assert_confirmation_required(root, &database, "untrusted")?;
    assert_trust_status(root, &database, "trusted")?;

    set_trust(root, &database, "untrusted")?;
    assert_trust_status(root, &database, "untrusted")?;
    Ok(())
}

#[test]
fn trust_decisions_are_specific_to_the_current_directory() -> io::Result<()> {
    let directory = tempfile::tempdir()?;
    let database = directory.path().join("workspace trust.sqlite3");
    let root = directory.path().join("workspace");
    let child = root.join("child");
    let sibling = directory.path().join("workspace-sibling");
    fs::create_dir_all(&child)?;
    fs::create_dir(&sibling)?;

    set_trust(&root, &database, "trusted")?;
    assert_trust_status(&child, &database, "undecided")?;
    assert_trust_status(&sibling, &database, "undecided")?;

    set_trust(&child, &database, "untrusted")?;
    assert_trust_status(&child, &database, "untrusted")?;
    assert_trust_status(&root, &database, "trusted")?;
    assert_trust_status(&sibling, &database, "undecided")?;
    Ok(())
}

#[test]
fn startup_check_requires_trust_for_the_source_worktree() -> io::Result<()> {
    let directory = tempfile::tempdir()?;
    let root = directory.path().join("repository");
    init_fixture_repository(&root)?;
    fs::write(root.join("tracked.txt"), b"committed\n")?;
    fixture_git(&root, &["add", "--", "tracked.txt"])?;
    commit_fixture(&root, &[])?;
    let oid = fixture_git(&root, &["rev-parse", "HEAD"])?;
    fs::write(root.join("tracked.txt"), b"local\n")?;
    fixture_git(&root, &["add", "--", "tracked.txt"])?;
    let index = fs::read(root.join(".git/index"))?;

    let database = directory.path().join("trust.sqlite3");
    let destination = directory.path().join("detached tree");
    let added = isolated_git_command(Command::new("git"), &root)
        .args(["worktree", "add", "--quiet", "--detach", "--"])
        .arg(&destination)
        .arg(oid.trim())
        .output()?;
    assert_success(&added);
    let destination = destination.canonicalize()?;
    let startup_check = || {
        git_command(&root, "startup-check")
            .arg("--trust-db")
            .arg(&database)
            .args(["--", oid.trim()])
            .arg(&destination)
            .arg("tracked.txt")
            .output()
    };
    assert_git_refusal(&startup_check()?, "current trust: Undecided");
    assert!(!database.exists());
    set_trust(&root, &database, "trusted")?;
    let checked = startup_check()?;
    assert_success(&checked);
    assert_eq!(checked.stdout, b"Transferable changes: 1\n");
    set_trust(&root, &database, "untrusted")?;
    let refused = startup_check()?;
    assert!(!refused.status.success());
    assert!(refused.stdout.is_empty());
    assert!(String::from_utf8_lossy(&refused.stderr).contains("current trust: Untrusted"));
    assert_eq!(fs::read(destination.join("tracked.txt"))?, b"committed\n");
    assert_eq!(fs::read(root.join("tracked.txt"))?, b"local\n");
    assert_eq!(fs::read(root.join(".git/index"))?, index);
    let detached = isolated_git_command(Command::new("git"), &destination)
        .args(["symbolic-ref", "--quiet", "HEAD"])
        .output()?;
    assert_eq!(detached.status.code(), Some(1));
    Ok(())
}

#[test]
fn startup_apply_requires_confirmation_trust_and_exact_detached_target() -> io::Result<()> {
    let directory = tempfile::tempdir()?;
    let parent = directory.path();
    let root = parent.join("repository");
    init_fixture_repository(&root)?;

    let paths = ["tracked.txt", "updated file.txt"];
    let committed: [&[u8]; 2] = [b"committed\n", b"original\n"];
    let working: [&[u8]; 2] = [b"staged\nunstaged\r\nlast line", b"modified\n"];
    for (path, bytes) in paths.into_iter().zip(committed) {
        fs::write(root.join(path), bytes)?;
    }
    fixture_git(&root, &["add", "--", paths[0], paths[1]])?;
    commit_fixture(&root, &[])?;
    let previous = fixture_git(&root, &["rev-parse", "HEAD"])?;
    // Both commits have identical trees; only the exact HEAD check can distinguish them.
    commit_fixture(&root, &["--allow-empty"])?;
    let head = fixture_git(&root, &["rev-parse", "HEAD"])?;

    let ordinary = parent.join("ordinary directory");
    fs::create_dir(&ordinary)?;
    for (path, bytes) in paths.into_iter().zip(committed) {
        fs::write(ordinary.join(path), bytes)?;
    }
    let wrong_head = parent.join("wrong head");
    let target = parent.join("detached tree");
    for (checkout, oid) in [(&wrong_head, previous.trim()), (&target, head.trim())] {
        let output = isolated_git_command(Command::new("git"), &root)
            .args(["worktree", "add", "--quiet", "--detach", "--"])
            .arg(checkout)
            .arg(oid)
            .output()?;
        assert_success(&output);
    }
    let ordinary = ordinary.canonicalize()?;
    let wrong_head = wrong_head.canonicalize()?;
    let target = target.canonicalize()?;

    fs::write(root.join(paths[0]), b"staged\n")?;
    fixture_git(&root, &["add", "--", paths[0]])?;
    for (path, bytes) in paths.into_iter().zip(working) {
        fs::write(root.join(path), bytes)?;
    }
    let source_index_path = root.join(".git/index");
    let target_index_path = fixture_git(&target, &["rev-parse", "--git-path", "index"])?;
    let target_index_path = target.join(target_index_path.trim());
    let source_index = fs::read(&source_index_path)?;
    let target_index = fs::read(&target_index_path)?;
    let assert_files = |checkout: &Path, expected: [&[u8]; 2]| -> io::Result<()> {
        for (path, bytes) in paths.into_iter().zip(expected) {
            let path = checkout.join(path);
            assert_eq!(fs::read(&path)?, bytes, "{path:?}");
        }
        Ok(())
    };

    let database = parent.join("trust.sqlite3");
    let startup_apply = |checkout: &Path, confirmed: bool| {
        let mut command = git_command(&root, "startup-apply");
        command.arg("--trust-db").arg(&database);
        if confirmed {
            command.arg("--confirm");
        }
        command
            .args(["--", head.trim()])
            .arg(checkout)
            .args(paths)
            .output()
    };

    let refused = startup_apply(&target, true)?;
    assert_git_refusal(&refused, "current trust: Undecided");
    assert!(!database.exists());
    assert_files(&target, committed)?;

    set_trust(&root, &database, "trusted")?;
    for (checkout, confirmed, error) in [
        (&target, false, "--confirm"),
        (&ordinary, true, "not a registered linked worktree"),
        (&wrong_head, true, "HEAD does not identify the exact commit"),
    ] {
        let refused = startup_apply(checkout, confirmed)?;
        assert_git_refusal(&refused, error);
        assert_files(checkout, committed)?;
    }
    assert_files(&root, working)?;
    assert_eq!(fs::read(&source_index_path)?, source_index);
    assert_eq!(fs::read(&target_index_path)?, target_index);

    // The clean first path is pending and sorts before the conflicting second path.
    let conflict = b"independent checkout edit\n";
    fs::write(target.join(paths[1]), conflict)?;
    let refused = startup_apply(&target, true)?;
    assert_git_refusal(&refused, "strict transfer conflicts with the current state");
    assert_git_refusal(&refused, paths[1]);
    assert_files(&target, [committed[0], conflict])?;
    assert_files(&root, working)?;
    assert_eq!(fs::read(&source_index_path)?, source_index);
    assert_eq!(fs::read(&target_index_path)?, target_index);
    fs::write(target.join(paths[1]), committed[1])?;

    for expected in [b"Applied changes: 2\n", b"Applied changes: 0\n"] {
        let applied = startup_apply(&target, true)?;
        assert_success(&applied);
        assert_eq!(&applied.stdout, expected);
        assert_files(&target, working)?;
        assert_files(&root, working)?;
        assert_eq!(fs::read(&source_index_path)?, source_index);
        assert_eq!(fs::read(&target_index_path)?, target_index);
    }

    let prepare = |destination: &Path, selected: &[&str]| {
        git_command(&root, "worktree-prepare")
            .arg("--trust-db")
            .arg(&database)
            .args(["--confirm", "--", head.trim()])
            .arg(destination)
            .args(selected)
            .output()
    };
    let combined = parent.join("combined checkout");
    fs::write(root.join("untracked.txt"), b"new file")?;
    let refused = prepare(&combined, &[paths[0], "untracked.txt"])?;
    assert_git_refusal(&refused, "cannot create");
    assert!(!combined.exists());
    let output = prepare(&combined, &paths)?;
    assert_success(&output);
    assert!(String::from_utf8_lossy(&output.stdout).ends_with("Applied changes: 2\n"));
    assert_files(&combined, working)?;

    // A checkout conversion can cause a conflict only after Git creates the tree.
    fixture_git(&root, &["config", "--local", "core.autocrlf", "true"])?;
    let converted = parent.join("converted checkout");
    let refused = prepare(&converted, &paths)?;
    assert_git_refusal(&refused, "but startup transfer failed");
    assert_git_refusal(&refused, "converted checkout");
    assert_files(&converted, [b"committed\r\n", b"original\r\n"])?;
    assert_files(&root, working)?;
    assert_eq!(fs::read(&source_index_path)?, source_index);
    Ok(())
}

fn init_fixture_repository(root: &Path) -> io::Result<()> {
    fs::create_dir(root)?;
    fixture_git(root, &["init", "--quiet", "--template="])?;
    fixture_git(root, &["config", "--local", "core.autocrlf", "false"])?;
    fixture_git(
        root,
        &[
            "config",
            "--local",
            "core.attributesFile",
            "missing-attributes",
        ],
    )?;
    Ok(())
}

fn commit_fixture(root: &Path, options: &[&str]) -> io::Result<()> {
    let output = isolated_git_command(Command::new("git"), root)
        .args([
            "-c",
            "user.name=Fixture",
            "-c",
            "user.email=fixture@example.invalid",
            "commit",
            "--quiet",
            "--no-gpg-sign",
            "-m",
            "Fixture",
        ])
        .args(options)
        .output()?;
    assert_success(&output);
    Ok(())
}

fn fixture_git(root: &Path, args: &[&str]) -> io::Result<String> {
    let output = isolated_git_command(Command::new("git"), root)
        .args(args)
        .output()?;
    assert_success(&output);
    String::from_utf8(output.stdout).map_err(io::Error::other)
}

fn isolated_git_command(mut command: Command, root: &Path) -> Command {
    command
        .current_dir(root)
        .env("GIT_CONFIG_GLOBAL", root.join("missing-global-config"))
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_COUNT", "0")
        .env("GIT_ATTR_NOSYSTEM", "1")
        .env_remove("GIT_CONFIG_PARAMETERS")
        .env_remove("GIT_DIR")
        .env_remove("GIT_COMMON_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .env_remove("GIT_OBJECT_DIRECTORY");
    command
}

fn git_command(root: &Path, subcommand: &str) -> Command {
    let mut command = isolated_git_command(binary::agentor(), root);
    command.args(["git", subcommand]);
    command
}

fn assert_git_refusal(output: &Output, expected: &str) {
    assert!(!output.status.success(), "{output:?}");
    assert!(output.stdout.is_empty(), "{output:?}");
    assert!(
        String::from_utf8_lossy(&output.stderr).contains(expected),
        "expected {expected:?}: {output:?}"
    );
}

fn trust_command(root: &Path, database: &Path, action: &str) -> Command {
    let mut command = binary::agentor();
    command
        .current_dir(root)
        .args(["workspace", action, "--trust-db"])
        .arg(database);
    command
}

fn assert_trust_status(root: &Path, database: &Path, expected: &str) -> io::Result<()> {
    let output = trust_command(root, database, "trust-status").output()?;
    assert_success(&output);
    let status: Value = serde_json::from_slice(&output.stdout)?;
    assert_eq!(status, json!({"status": expected}), "{}", root.display());
    Ok(())
}

fn set_trust(root: &Path, database: &Path, decision: &str) -> io::Result<()> {
    let output = trust_command(root, database, "trust-set")
        .args(["--confirm", decision])
        .output()?;
    assert_success(&output);
    assert!(output.stdout.is_empty(), "{output:?}");
    Ok(())
}

fn assert_confirmation_required(root: &Path, database: &Path, decision: &str) -> io::Result<()> {
    let output = trust_command(root, database, "trust-set")
        .arg(decision)
        .output()?;
    assert!(!output.status.success(), "{output:?}");
    assert!(output.stdout.is_empty(), "{output:?}");
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("--confirm"),
        "{output:?}"
    );
    Ok(())
}

fn assert_success(output: &Output) {
    assert!(output.status.success(), "{output:?}");
    assert!(output.stderr.is_empty(), "{output:?}");
}
