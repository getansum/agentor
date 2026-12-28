use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use agentor_git::{
    AddWorktreeError, CancellationToken, Change, CheckWorktreeError, CommitEntryKind, CommitFile,
    CommitOid, Conflict, GitError, GitOperation, GitRead, ReadCommitFileError, RenameKind,
    Repository, RepositoryPath, StatusEntry, Worktree, WorktreeFlag, WorktreeHead,
};
use tempfile::{TempDir, tempdir};

fn command(directory: &Path, args: &[&str]) -> Output {
    Command::new("git")
        .current_dir(directory)
        .env("GIT_CONFIG_GLOBAL", directory.join("missing-global-config"))
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .args([
            "-c",
            "user.name=Agentor Test",
            "-c",
            "user.email=agentor@example.invalid",
            "-c",
            "commit.gpgsign=false",
            "-c",
            "core.hooksPath=missing-hooks",
        ])
        .args(args)
        .output()
        .unwrap_or_else(|error| panic!("could not start Git: {error}"))
}

fn git(directory: &Path, args: &[&str]) {
    let output = command(directory, args);
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn git_stdout(directory: &Path, args: &[&str]) -> String {
    let output = command(directory, args);
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout)
        .unwrap_or_else(|error| panic!("expected UTF-8 for git {args:?}: {error}"))
        .trim_end()
        .to_owned()
}

fn local_repo() -> TempDir {
    let temp =
        tempdir().unwrap_or_else(|error| panic!("could not make temporary directory: {error}"));
    git(
        temp.path(),
        &["init", "-q", "--initial-branch=main", "--template="],
    );
    temp
}

fn add_worktree_fixture(object_format: &str) -> (TempDir, Repository) {
    let temp = tempdir().unwrap_or_else(|error| panic!("could not create fixture: {error}"));
    let source = temp.path().join("source");
    fs::create_dir(&source).unwrap_or_else(|error| panic!("could not create source: {error}"));
    git(
        &source,
        &[
            "init",
            "-q",
            "--initial-branch=main",
            "--template=",
            object_format,
        ],
    );
    git(&source, &["config", "--local", "core.autocrlf", "false"]);
    write(&source, "content.txt", "committed\n");
    git(&source, &["add", "content.txt"]);
    git(&source, &["commit", "-qm", "initial"]);
    (temp, discover(&source))
}

fn commit_oid(repo: &Repository, revision: &str) -> CommitOid {
    git_stdout(repo.root(), &["rev-parse", revision])
        .parse()
        .unwrap_or_else(|error| panic!("invalid fixture OID for {revision}: {error}"))
}

fn repository_path(path: &str) -> RepositoryPath {
    RepositoryPath::new(path).unwrap_or_else(|error| panic!("invalid fixture path: {error}"))
}

#[test]
fn oversized_diff_stops_git_including_the_windows_launcher()
-> Result<(), Box<dyn std::error::Error>> {
    let (_temp, repo) = add_worktree_fixture("--object-format=sha1");
    // Exceed the pipe capacity many times, even after the first overflowing byte.
    fs::write(
        repo.root().join("content.txt"),
        "line of text\n".repeat(200_000),
    )?;
    let (tx, rx) = std::sync::mpsc::channel();
    let token = CancellationToken::new();
    let worker_token = token.clone();
    let worker = std::thread::spawn(move || {
        let result = repo.read_text(GitRead::Diff { staged: false }, 65536, &worker_token);
        let _ = tx.send(result);
    });
    let result = rx.recv_timeout(std::time::Duration::from_secs(10))?;
    worker.join().map_err(|_| "Git worker panicked")?;
    assert!(
        matches!(
            &result,
            Err(GitError::InvalidOutput {
                operation: GitOperation::Diff,
                reason: "stdout exceeded its byte limit",
                ..
            })
        ),
        "{:?}",
        result.err()
    );
    assert!(!token.is_cancelled());
    Ok(())
}

#[test]
fn git_text_accepts_exact_limit_and_honors_cancellation() -> Result<(), Box<dyn std::error::Error>>
{
    let (_temp, repo) = add_worktree_fixture("--object-format=sha1");
    let status = repo.status_text(4096)?;
    assert_eq!(repo.status_text(status.len())?, status);
    assert!(repo.diff_text(false, 0)?.is_empty());
    let token = CancellationToken::new();
    token.cancel();
    assert!(matches!(repo.read_text(GitRead::Status, 4096, &token),
        Err(GitError::Run { source, .. }) if source.kind() == std::io::ErrorKind::Interrupted));
    assert!(
        matches!(Repository::discover_with_cancellation(repo.root(), &token),
        Err(GitError::Run { source, .. }) if source.kind() == std::io::ErrorKind::Interrupted)
    );
    Ok(())
}

#[test]
fn reads_exact_committed_bytes_with_a_hard_limit() {
    let (_temp, repo) = add_worktree_fixture("--object-format=sha256");
    let root = repo.root();
    let initial = commit_oid(&repo, "HEAD");
    fs::create_dir(root.join("nested"))
        .unwrap_or_else(|error| panic!("could not create nested fixture: {error}"));
    let name = "nested/--data é.bin";
    let contents = b"\0\xff\r\n\x01";
    fs::write(root.join(name), contents)
        .unwrap_or_else(|error| panic!("could not write binary fixture: {error}"));
    write(root, "empty", "");
    git(root, &["add", "--", name, "empty"]);
    git(root, &["update-index", "--chmod=+x", "--", name]);
    git(root, &["commit", "-qm", "binary file"]);
    let binary = commit_oid(&repo, "HEAD");
    write(root, name, "later commit\n");
    git(root, &["commit", "-qam", "later"]);
    git(root, &["replace", binary.as_str(), "HEAD"]);
    let original_blob = commit_oid(&repo, &format!("{}:{name}", binary.as_str()));
    git(
        root,
        &["replace", original_blob.as_str(), &format!("HEAD:{name}")],
    );
    write(root, name, "staged\n");
    git(root, &["add", "--", name]);
    write(root, name, "unstaged\n");
    write(root, ".gitattributes", "*.bin filter=fixture\n");
    git(root, &["config", "filter.fixture.smudge", "exit 1"]);
    git(root, &["config", "filter.fixture.required", "true"]);
    let index = repo.git_dir().join("index");
    let before = fs::read(&index).unwrap_or_else(|error| panic!("could not read index: {error}"));

    let reader = repo
        .open_commit(&binary)
        .unwrap_or_else(|error| panic!("could not open fixture commit: {error}"));
    let path = repository_path(name);
    assert_eq!(
        reader.read_file(&path, contents.len()).ok(),
        Some(Some(CommitFile {
            bytes: contents.to_vec(),
            executable: true,
        }))
    );
    assert!(matches!(
        reader.read_file(&path, contents.len() - 1),
        Err(ReadCommitFileError::TooLarge { size: 5, limit: 4 })
    ));
    assert!(matches!(
        repo.read_commit_file(&initial, &path, 5),
        Ok(None)
    ));
    assert_eq!(
        reader.read_file(&repository_path("empty"), 0).ok(),
        Some(Some(CommitFile {
            bytes: Vec::new(),
            executable: false,
        }))
    );
    assert!(matches!(
        reader.read_file(&repository_path(":(icase)EMPTY"), 0),
        Ok(None)
    ));
    assert!(matches!(
        reader.read_file(&repository_path("nested/*.bin"), 5),
        Ok(None)
    ));
    assert!(matches!(
        repo.read_commit_file(&binary, &repository_path(r"nested\--data é.bin"), 5),
        Ok(None)
    ));
    assert_eq!(fs::read(index).ok(), Some(before));
    assert_eq!(
        fs::read(root.join(name)).ok().as_deref(),
        Some(b"unstaged\n".as_slice())
    );
}

#[test]
fn rejects_nonregular_entries_and_noncommit_objects() {
    let (_temp, repo) = add_worktree_fixture("--object-format=sha1");
    let root = repo.root();
    let initial = commit_oid(&repo, "HEAD");
    let blob = commit_oid(&repo, "HEAD:content.txt");
    git(root, &["tag", "-a", "-m", "annotated", "annotated"]);
    let tag = commit_oid(&repo, "refs/tags/annotated");
    // Construct the symlink and gitlink in the index without OS symlink
    // privileges, a submodule checkout, or a remote.
    for (mode, oid, path) in [
        ("120000", &blob, "link"),
        ("160000", &initial, "submodule"),
        ("100644", &blob, "nested/file"),
    ] {
        let record = format!("{mode},{},{path}", oid.as_str());
        git(root, &["update-index", "--add", "--cacheinfo", &record]);
    }
    git(root, &["commit", "-qm", "entry types"]);
    let commit = commit_oid(&repo, "HEAD");
    for (path, expected) in [
        ("link", CommitEntryKind::Symlink),
        ("submodule", CommitEntryKind::Submodule),
        ("nested", CommitEntryKind::Tree),
    ] {
        assert!(matches!(
            repo.read_commit_file(&commit, &repository_path(path), 0),
            Err(ReadCommitFileError::NotRegularFile { kind }) if kind == expected
        ));
    }
    for path in ["link/file", "submodule/content.txt", "nested/missing"] {
        assert!(matches!(
            repo.read_commit_file(&commit, &repository_path(path), 0),
            Ok(None)
        ));
    }
    let path = repository_path("content.txt");
    assert!(matches!(
        repo.open_commit(&tag),
        Err(ReadCommitFileError::CommitMismatch { .. })
    ));
    assert!(matches!(
        repo.read_commit_file(&blob, &path, 30),
        Err(ReadCommitFileError::Git(_))
    ));

    // Missing local objects are distinct from absence, including a subtree
    // needed to determine whether a deeper entry exists.
    let tree = commit_oid(&repo, "HEAD:nested");
    for (oid, path) in [(blob, path), (tree, repository_path("nested/file"))] {
        let (prefix, suffix) = oid.as_str().split_at(2);
        fs::remove_file(repo.git_dir().join("objects").join(prefix).join(suffix))
            .unwrap_or_else(|error| panic!("could not remove fixture object: {error}"));
        assert!(matches!(
            repo.read_commit_file(&commit, &path, 30),
            Err(ReadCommitFileError::Git(_))
        ));
    }
}

#[cfg(unix)]
#[test]
fn reads_a_literal_name_with_pathspec_magic_and_native_bytes() {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;

    let (_temp, repo) = add_worktree_fixture("--object-format=sha1");
    let root = repo.root();
    // APFS rejects invalid UTF-8 before Git can see the name.
    let name = if cfg!(target_os = "macos") {
        OsStr::new(":(glob)*\t\n猫")
    } else {
        OsStr::from_bytes(b":(glob)*\t\n\xff")
    };
    fs::write(root.join(name), b"literal")
        .unwrap_or_else(|error| panic!("could not create fixture: {error}"));
    git(root, &["add", "--all"]);
    git(root, &["commit", "-qm", "literal name"]);
    let path =
        RepositoryPath::new(name).unwrap_or_else(|error| panic!("invalid fixture path: {error}"));
    assert_eq!(
        repo.read_commit_file(&commit_oid(&repo, "HEAD"), &path, 7)
            .ok(),
        Some(Some(CommitFile {
            bytes: b"literal".to_vec(),
            executable: false,
        }))
    );
}

#[test]
fn rejects_ambiguous_repository_paths() {
    for path in [
        "",
        "/absolute",
        "dir/",
        "dir//file",
        "./file",
        "dir/../file",
        "nul\0byte",
    ] {
        assert!(RepositoryPath::new(path).is_err(), "accepted {path:?}");
    }
}

fn canonical(path: &Path) -> PathBuf {
    path.canonicalize()
        .unwrap_or_else(|error| panic!("could not canonicalize {path:?}: {error}"))
}

#[test]
fn adds_detached_worktree_at_exact_commit_without_changing_source() {
    let (temp, source) = add_worktree_fixture("--object-format=sha1");
    let commit = commit_oid(&source, "HEAD");
    write(source.root(), "content.txt", "later commit\n");
    git(source.root(), &["commit", "-qam", "later"]);
    let source_head = commit_oid(&source, "HEAD");
    write(source.root(), "content.txt", "staged\n");
    git(source.root(), &["add", "content.txt"]);
    write(source.root(), "content.txt", "unstaged\n");
    write(source.root(), "untracked.txt", "untracked\n");
    let index = source.git_dir().join("index");
    let before = fs::read(&index).unwrap_or_else(|error| panic!("could not read index: {error}"));
    let destination = temp.path().join("--linked tree é");

    let created = source
        .add_detached_worktree(&commit, &destination)
        .unwrap_or_else(|error| panic!("could not add worktree: {error}"));
    assert_eq!(canonical(&created), canonical(&destination));
    let linked = discover(&created);
    assert_eq!(commit_oid(&linked, "HEAD"), commit);
    assert_eq!(
        source
            .worktrees()
            .ok()
            .and_then(|list| list.into_iter().find(|entry| entry.path == linked.root()))
            .map(|entry| entry.head),
        Some(WorktreeHead::Detached {
            commit: Some(commit.as_str().into())
        })
    );
    assert_eq!(
        fs::read(linked.root().join("content.txt")).ok().as_deref(),
        Some(b"committed\n".as_slice())
    );
    assert!(!linked.root().join("untracked.txt").exists());
    assert_eq!(fs::read(index).ok(), Some(before));
    assert_eq!(
        fs::read(source.root().join("content.txt")).ok().as_deref(),
        Some(b"unstaged\n".as_slice())
    );
    assert_eq!(commit_oid(&source, "HEAD"), source_head);
    assert_eq!(
        git_stdout(source.root(), &["symbolic-ref", "HEAD"]),
        "refs/heads/main"
    );
}

#[test]
fn clean_checkout_removal_preserves_ignored_content_and_locked_trees()
-> Result<(), Box<dyn std::error::Error>> {
    let (temp, source) = add_worktree_fixture("--object-format=sha1");
    write(source.root(), ".gitignore", "ignored.txt\n");
    git(source.root(), &["add", ".gitignore"]);
    git(source.root(), &["commit", "-qm", "ignore fixture"]);
    let commit = commit_oid(&source, "HEAD");
    let checkout = source.add_detached_worktree(&commit, temp.path().join("employee"))?;
    let linked = discover(&checkout);
    let git_dir = linked.git_dir();

    // The creation API returns a Git-compatible Windows path while the check
    // API returns a canonical one. Both must identify the same checkout.
    let canonical_checkout = source.check_detached_worktree(&commit, &checkout)?;
    for path in [&checkout, &canonical_checkout] {
        source.check_clean_detached(&commit, path, git_dir)?;
    }
    let wrong_git_dir = source
        .remove_clean_detached(&commit, &checkout, source.git_dir())
        .expect_err("must not remove a checkout with the wrong Git directory");
    assert_eq!(wrong_git_dir.to_string(), "worktree Git directory changed");

    write(&checkout, "ignored.txt", "preserve me");
    let ignored = source
        .remove_clean_detached(&commit, &checkout, git_dir)
        .expect_err("must preserve ignored files");
    assert_eq!(
        ignored.to_string(),
        "worktree contains untracked or ignored content"
    );
    assert_eq!(fs::read(checkout.join("ignored.txt"))?, b"preserve me");
    fs::remove_file(checkout.join("ignored.txt"))?;

    let argument = checkout.to_str().ok_or("non UTF-8 test path")?;
    git(source.root(), &["worktree", "lock", argument]);
    let locked = source
        .remove_clean_detached(&commit, &canonical_checkout, git_dir)
        .expect_err("must preserve locked worktrees");
    assert_eq!(locked.to_string(), "worktree is locked");
    assert!(checkout.exists());
    git(source.root(), &["worktree", "unlock", argument]);

    source.remove_clean_detached(&commit, &checkout, git_dir)?;
    assert!(!checkout.exists());
    assert_eq!(source.worktrees()?.len(), 1);
    assert_eq!(fs::read(source.root().join("content.txt"))?, b"committed\n");
    Ok(())
}

#[test]
fn adds_worktree_from_linked_source_in_sha256_repository() {
    let (temp, main) = add_worktree_fixture("--object-format=sha256");
    let commit = commit_oid(&main, "HEAD");
    assert_eq!(commit.as_str().len(), 64);
    git(
        main.root(),
        &["worktree", "add", "-q", "--detach", "linked", "HEAD"],
    );
    let linked = discover(&main.root().join("linked"));

    let created = linked
        .add_detached_worktree(&commit, temp.path().join("new"))
        .unwrap_or_else(|error| panic!("could not add worktree from linked source: {error}"));
    assert_eq!(commit_oid(&discover(&created), "HEAD"), commit);
    assert_eq!(main.worktrees().map(|list| list.len()).ok(), Some(3));
}

#[test]
fn checks_exact_detached_worktree_without_touching_working_files_or_indexes() {
    let (temp, source) = add_worktree_fixture("--object-format=sha256");
    let commit = commit_oid(&source, "HEAD");
    let checkout = source
        .add_detached_worktree(&commit, temp.path().join("target tree é"))
        .unwrap_or_else(|error| panic!("could not add target: {error}"));
    let target = discover(&checkout);
    write(target.root(), "content.txt", "staged\n");
    git(target.root(), &["add", "content.txt"]);
    write(target.root(), "content.txt", "unstaged\n");
    git(
        source.root(),
        &["update-index", "--chmod=+x", "content.txt"],
    );
    write(target.root(), ".gitattributes", "*.txt filter=fixture\n");
    git(
        source.root(),
        &["config", "filter.fixture.required", "true"],
    );
    git(source.root(), &["config", "filter.fixture.clean", "exit 1"]);
    git(
        source.root(),
        &["config", "filter.fixture.smudge", "exit 1"],
    );
    let metadata_before: Vec<_> = [&source, &target]
        .into_iter()
        .flat_map(|repo| [repo.git_dir().join("index"), repo.git_dir().join("HEAD")])
        .map(|path| {
            let bytes =
                fs::read(&path).unwrap_or_else(|error| panic!("could not read {path:?}: {error}"));
            (path, bytes)
        })
        .collect();

    let checked = source
        .check_detached_worktree(&commit, &checkout)
        .unwrap_or_else(|error| panic!("could not check target: {error}"));
    assert_eq!(checked, canonical(&checkout));
    assert_eq!(
        source.check_detached_worktree(&commit, &checked).ok(),
        Some(checked)
    );
    assert_eq!(
        fs::read(target.root().join("content.txt")).ok().as_deref(),
        Some(b"unstaged\n".as_slice())
    );
    for (path, bytes) in metadata_before {
        assert_eq!(fs::read(&path).ok(), Some(bytes), "changed {path:?}");
    }
}

#[test]
fn rejects_unregistered_main_branch_wrong_head_and_nonroot_destinations() {
    let (temp, main) = add_worktree_fixture("--object-format=sha1");
    let commit = commit_oid(&main, "HEAD");
    let checkout = main
        .add_detached_worktree(&commit, temp.path().join("target"))
        .unwrap_or_else(|error| panic!("could not add target: {error}"));
    let target = discover(&checkout);
    let nested = checkout.join("nested");
    fs::create_dir(&nested).unwrap_or_else(|error| panic!("could not create nested path: {error}"));
    for path in [
        nested,
        checkout.join("."),
        temp.path().join("target/../target"),
    ] {
        assert!(
            main.check_detached_worktree(&commit, &path).is_err(),
            "accepted {path:?}"
        );
    }
    assert!(matches!(
        main.check_detached_worktree(&commit, "target"),
        Err(CheckWorktreeError::InvalidDestination { .. })
    ));
    assert!(matches!(
        main.check_detached_worktree(&commit, temp.path().join("missing")),
        Err(CheckWorktreeError::InspectPath { .. })
    ));
    assert!(matches!(
        main.check_detached_worktree(&commit, main.root()),
        Err(CheckWorktreeError::InsideSource { .. })
    ));
    git(main.root(), &["switch", "-q", "--detach"]);
    assert!(matches!(
        target.check_detached_worktree(&commit, main.root()),
        Err(CheckWorktreeError::NotLinked { .. })
    ));

    let other = local_repo();
    assert!(matches!(
        main.check_detached_worktree(&commit, canonical(other.path())),
        Err(CheckWorktreeError::NotLinked { .. })
    ));
    git(target.root(), &["switch", "-qc", "active"]);
    assert_eq!(
        main.check_linked_worktree(&checkout).ok(),
        Some(canonical(&checkout))
    );
    assert!(main.check_linked_worktree(checkout.join("nested")).is_err());
    assert!(main.check_linked_worktree(canonical(other.path())).is_err());
    assert!(matches!(
        main.check_detached_worktree(&commit, &checkout),
        Err(CheckWorktreeError::NotDetached { .. })
    ));
    git(target.root(), &["switch", "-q", "--detach"]);
    git(
        target.root(),
        &["commit", "-qm", "new head", "--allow-empty"],
    );
    assert!(matches!(
        main.check_detached_worktree(&commit, &checkout),
        Err(CheckWorktreeError::CommitMismatch { .. })
    ));

    let second = target
        .add_detached_worktree(&commit, temp.path().join("second"))
        .unwrap_or_else(|error| panic!("could not add second target: {error}"));
    assert_eq!(
        target.check_detached_worktree(&commit, &second).ok(),
        Some(canonical(&second))
    );
    // A valid .git file alone does not make its enclosing path registered.
    fs::copy(second.join(".git"), temp.path().join(".git"))
        .unwrap_or_else(|error| panic!("could not copy gitfile: {error}"));
    assert!(matches!(
        main.check_detached_worktree(&commit, canonical(temp.path())),
        Err(CheckWorktreeError::NotLinked { .. })
    ));
    // Nor can a registry entry for one worktree vouch for another's .git file.
    fs::copy(second.join(".git"), checkout.join(".git"))
        .unwrap_or_else(|error| panic!("could not replace gitfile: {error}"));
    let target_head = commit_oid(&target, "HEAD");
    assert!(main.check_linked_worktree(&checkout).is_err());
    assert!(matches!(
        main.check_detached_worktree(&target_head, &checkout),
        Err(CheckWorktreeError::NotLinked { .. })
    ));
}

#[cfg(unix)]
#[test]
fn rejects_symlink_aliases_and_linked_worktree_inside_source() {
    use std::os::unix::fs::symlink;

    let (temp, source) = add_worktree_fixture("--object-format=sha1");
    let commit = commit_oid(&source, "HEAD");
    let source_alias = temp.path().join("source alias");
    symlink(source.root(), &source_alias)
        .unwrap_or_else(|error| panic!("could not link source: {error}"));
    assert!(matches!(
        source.check_detached_worktree(&commit, &source_alias),
        Err(CheckWorktreeError::InsideSource { .. })
    ));

    let checkout = source
        .add_detached_worktree(&commit, temp.path().join("target"))
        .unwrap_or_else(|error| panic!("could not add target: {error}"));
    let target_alias = temp.path().join("target alias");
    symlink(checkout, &target_alias)
        .unwrap_or_else(|error| panic!("could not link target: {error}"));
    assert!(matches!(
        source.check_detached_worktree(&commit, &target_alias),
        Err(CheckWorktreeError::InvalidDestination { .. })
    ));
    git(
        source.root(),
        &["worktree", "add", "-q", "--detach", "nested"],
    );
    assert!(matches!(
        source.check_detached_worktree(&commit, source.root().join("nested")),
        Err(CheckWorktreeError::InsideSource { .. })
    ));
}

#[test]
fn rejects_invalid_destinations_and_noncommit_objects_before_checkout() {
    let (temp, source) = add_worktree_fixture("--object-format=sha1");
    let commit = commit_oid(&source, "HEAD");
    let existing = temp.path().join("existing");
    fs::create_dir(&existing).unwrap_or_else(|error| panic!("could not create fixture: {error}"));
    let nested = source.root().join("nested");
    let absent_parent = temp.path().join("missing").join("target");
    let absent = temp.path().join("new worktree");

    assert!(matches!(
        source.add_detached_worktree(&commit, "relative"),
        Err(AddWorktreeError::InvalidDestination { .. })
    ));
    assert!(matches!(
        source.add_detached_worktree(&commit, &existing),
        Err(AddWorktreeError::DestinationExists { .. })
    ));
    assert!(matches!(
        source.add_detached_worktree(&commit, &nested),
        Err(AddWorktreeError::InsideSource { .. })
    ));
    assert!(matches!(
        source.add_detached_worktree(&commit, &absent_parent),
        Err(AddWorktreeError::InspectPath { .. })
    ));
    assert!(!nested.exists());
    assert!(!absent_parent.exists());

    let blob = commit_oid(&source, "HEAD:content.txt");
    git(
        source.root(),
        &["tag", "-a", "-m", "annotated", "annotated"],
    );
    let tag = commit_oid(&source, "refs/tags/annotated");
    for invalid in [blob, tag] {
        assert!(source.add_detached_worktree(&invalid, &absent).is_err());
        assert!(!absent.exists());
    }
    assert_eq!(source.worktrees().map(|list| list.len()).ok(), Some(1));
}

#[cfg(unix)]
#[test]
fn checks_canonical_parent_and_dangling_destination_symlink() {
    use std::os::unix::fs::symlink;

    let (temp, source) = add_worktree_fixture("--object-format=sha1");
    let commit = commit_oid(&source, "HEAD");
    let alias = temp.path().join("source alias");
    symlink(source.root(), &alias).unwrap_or_else(|error| panic!("could not link source: {error}"));
    assert!(matches!(
        source.add_detached_worktree(&commit, alias.join("nested")),
        Err(AddWorktreeError::InsideSource { .. })
    ));
    let dangling = temp.path().join("dangling");
    symlink(temp.path().join("missing"), &dangling)
        .unwrap_or_else(|error| panic!("could not create dangling link: {error}"));
    assert!(matches!(
        source.add_detached_worktree(&commit, &dangling),
        Err(AddWorktreeError::DestinationExists { .. })
    ));
    assert!(dangling.is_symlink());
}

fn write(root: &Path, path: &str, content: &str) {
    fs::write(root.join(path), content)
        .unwrap_or_else(|error| panic!("could not write {path}: {error}"));
}

fn discover(directory: &Path) -> Repository {
    match Repository::discover(directory) {
        Ok(Some(repo)) => repo,
        other => panic!("expected repository: {other:?}"),
    }
}

#[test]
fn discovers_nested_and_linked_worktrees() {
    let temp = local_repo();
    let main = temp.path();
    let nested = main.join("nested path");
    fs::create_dir(&nested)
        .unwrap_or_else(|error| panic!("could not make nested directory: {error}"));
    let main_repo = discover(main);
    assert_eq!(main_repo, discover(&nested));
    assert!(main_repo.root().join(".git").is_dir());
    assert!(main_repo.git_dir().join("HEAD").is_file());

    git(main, &["commit", "-qm", "initial", "--allow-empty"]);
    git(main, &["worktree", "add", "-qb", "linked", "linked tree"]);
    let linked = discover(&main.join("linked tree"));
    assert_ne!(linked.git_dir(), main_repo.git_dir());
    assert!(linked.root().join(".git").is_file());
    write(linked.root(), "local.txt", "new file\n");
    let status = linked
        .status()
        .unwrap_or_else(|error| panic!("could not read linked worktree: {error}"));
    assert_eq!(
        status.entries(),
        &[StatusEntry::Untracked {
            path: "local.txt".into()
        }]
    );
}

#[test]
fn lists_worktrees_from_main_and_linked_roots() {
    let temp = local_repo();
    let main = discover(temp.path());
    assert_eq!(
        main.worktrees()
            .unwrap_or_else(|error| panic!("could not list unborn worktree: {error}")),
        vec![Worktree {
            path: main.root().into(),
            head: WorktreeHead::Branch {
                reference: b"refs/heads/main".to_vec(),
                commit: None
            },
            locked: None,
            prunable: None,
        }]
    );

    git(main.root(), &["commit", "-qm", "initial", "--allow-empty"]);
    let name = "linked tree é";
    let reason = "first line\nsecond line";
    git(main.root(), &["worktree", "add", "-q", "--detach", name]);
    git(main.root(), &["worktree", "lock", "--reason", reason, name]);
    let linked = discover(&main.root().join(name));
    let list = main
        .worktrees()
        .unwrap_or_else(|error| panic!("could not list main worktrees: {error}"));
    assert_eq!(
        linked
            .worktrees()
            .unwrap_or_else(|error| panic!("could not list from linked worktree: {error}")),
        list
    );
    let [main_entry, linked_entry] = list.as_slice() else {
        panic!("expected main and linked worktrees: {list:?}");
    };
    assert_eq!(main_entry.path, main.root());
    assert_eq!(linked_entry.path, linked.root());
    let WorktreeHead::Branch {
        reference,
        commit: Some(commit),
    } = &main_entry.head
    else {
        panic!("expected the main branch and commit: {main_entry:?}");
    };
    assert_eq!(reference, b"refs/heads/main");
    assert_eq!(
        linked_entry.head,
        WorktreeHead::Detached {
            commit: Some(commit.clone())
        }
    );
    assert_eq!(
        linked_entry.locked,
        Some(WorktreeFlag {
            reason: Some(reason.as_bytes().to_vec())
        })
    );
    assert_eq!(linked_entry.prunable, None);

    git(main.root(), &["worktree", "unlock", name]);
    fs::remove_file(linked.root().join(".git"))
        .unwrap_or_else(|error| panic!("could not remove fixture worktree gitfile: {error}"));
    let list = main
        .worktrees()
        .unwrap_or_else(|error| panic!("could not list stale worktree: {error}"));
    let [_, stale] = list.as_slice() else {
        panic!("expected the stale worktree to remain registered: {list:?}");
    };
    assert_eq!(stale.path, linked.root());
    assert_eq!(stale.locked, None);
    assert!(
        stale
            .prunable
            .as_ref()
            .and_then(|flag| flag.reason.as_ref())
            .is_some_and(|reason| !reason.is_empty())
    );
    assert!(linked.git_dir().is_dir());
}

#[test]
fn lists_bare_main_from_its_linked_worktree() {
    let temp = local_repo();
    let root = temp.path();
    git(root, &["commit", "-qm", "initial", "--allow-empty"]);
    git(root, &["clone", "--local", "--bare", ".", "bare.git"]);
    let bare = root.join("bare.git");
    git(
        &bare,
        &["worktree", "add", "-q", "--detach", "../linked", "main"],
    );

    let linked = discover(&root.join("linked"));
    let list = linked
        .worktrees()
        .unwrap_or_else(|error| panic!("could not list worktrees of bare repository: {error}"));
    let [bare_entry, linked_entry] = list.as_slice() else {
        panic!("expected bare and linked worktrees: {list:?}");
    };
    assert_eq!(bare_entry.path, linked.root().with_file_name("bare.git"));
    assert_eq!(bare_entry.head, WorktreeHead::Bare);
    assert_eq!(linked_entry.path, linked.root());
    assert!(matches!(
        linked_entry.head,
        WorktreeHead::Detached { commit: Some(_) }
    ));
}

#[test]
fn distinguishes_outside_bare_and_invalid_directories() {
    let temp =
        tempdir().unwrap_or_else(|error| panic!("could not make temporary directory: {error}"));
    assert!(matches!(Repository::discover(temp.path()), Ok(None)));
    assert!(matches!(
        Repository::discover(temp.path().join("missing")),
        Err(GitError::Run {
            operation: GitOperation::Discover,
            ..
        })
    ));

    git(temp.path(), &["init", "--bare", "-q"]);
    assert!(matches!(
        Repository::discover(temp.path()),
        Err(GitError::NoWorkTree { .. })
    ));
}

#[test]
fn reports_index_and_worktree_independently_without_writing_the_index() {
    let temp = local_repo();
    let root = temp.path();
    let repo = discover(root);
    assert!(repo.status().is_ok_and(|status| status.is_clean()));

    write(root, ".gitignore", "*.ignore\n");
    write(root, "two states.txt", "original\n");
    write(root, "delete.txt", "delete me\n");
    write(root, "before é.txt", "rename me\n");
    git(root, &["add", "."]);
    git(root, &["commit", "-qm", "initial"]);

    write(root, "two states.txt", "staged\n");
    git(root, &["add", "two states.txt"]);
    write(root, "two states.txt", "unstaged\n");
    git(root, &["mv", "before é.txt", "after é.txt"]);
    fs::remove_file(root.join("delete.txt"))
        .unwrap_or_else(|error| panic!("could not remove fixture file: {error}"));
    write(root, "excluded.ignore", "ignored\n");
    write(root, "intent.txt", "add me\n");
    git(root, &["add", "--intent-to-add", "intent.txt"]);
    fs::create_dir(root.join("new folder"))
        .unwrap_or_else(|error| panic!("could not make untracked directory: {error}"));
    write(root, "new folder/leading space.txt", "not in index\n");

    let index_path = repo.git_dir().join("index");
    let index_before =
        fs::read(&index_path).unwrap_or_else(|error| panic!("could not read index: {error}"));
    let status = repo
        .status()
        .unwrap_or_else(|error| panic!("could not read status: {error}"));
    let index_after =
        fs::read(&index_path).unwrap_or_else(|error| panic!("could not re-read index: {error}"));
    assert_eq!(index_after, index_before);
    assert!(!status.is_clean());
    let entry = |name| {
        status
            .entries()
            .iter()
            .find(|entry| entry.path() == Path::new(name))
    };
    assert_eq!(status.entries().len(), 5);
    assert!(
        matches!(entry("two states.txt"), Some(StatusEntry::Tracked { changes, .. }) if changes.index == Change::Modified && changes.worktree == Change::Modified)
    );
    assert!(
        matches!(entry("delete.txt"), Some(StatusEntry::Tracked { changes, .. }) if changes.index == Change::Unmodified && changes.worktree == Change::Deleted)
    );
    assert!(
        matches!(entry("intent.txt"), Some(StatusEntry::Tracked { changes, .. }) if changes.index == Change::Unmodified && changes.worktree == Change::Added)
    );
    assert!(
        matches!(entry("after é.txt"), Some(StatusEntry::RenamedOrCopied { original_path, changes, kind: RenameKind::Rename, .. }) if original_path == Path::new("before é.txt") && changes.index == Change::Renamed && changes.worktree == Change::Unmodified)
    );
    assert!(matches!(
        entry("new folder/leading space.txt"),
        Some(StatusEntry::Untracked { .. })
    ));
}

#[test]
fn reports_merge_conflicts() {
    let temp = local_repo();
    let root = temp.path();
    write(root, "conflict.txt", "base\n");
    git(root, &["add", "."]);
    git(root, &["commit", "-qm", "base"]);
    git(root, &["switch", "-qc", "other"]);
    write(root, "conflict.txt", "theirs\n");
    git(root, &["commit", "-qam", "other edit"]);
    git(root, &["switch", "-q", "main"]);
    write(root, "conflict.txt", "ours\n");
    git(root, &["commit", "-qam", "main edit"]);
    assert_eq!(command(root, &["merge", "other"]).status.code(), Some(1));

    let status = discover(root)
        .status()
        .unwrap_or_else(|error| panic!("could not read merge status: {error}"));
    assert_eq!(
        status.entries(),
        &[StatusEntry::Unmerged {
            path: "conflict.txt".into(),
            conflict: Conflict::BothModified,
            submodule: None,
        }]
    );
}

#[cfg(unix)]
#[test]
fn preserves_unix_path_bytes() {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;

    let temp = local_repo();
    let path = if cfg!(target_os = "macos") {
        Path::new("file\nwith\t猫byte")
    } else {
        Path::new(OsStr::from_bytes(b"file\nwith\t\xffbyte"))
    };
    fs::write(temp.path().join(path), "content")
        .unwrap_or_else(|error| panic!("could not make fixture path: {error}"));
    let status = discover(temp.path())
        .status()
        .unwrap_or_else(|error| panic!("could not read status: {error}"));
    assert_eq!(
        status.entries(),
        &[StatusEntry::Untracked { path: path.into() }]
    );
}
