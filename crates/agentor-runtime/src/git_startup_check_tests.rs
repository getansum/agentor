use std::error::Error;
use std::fs;
use std::io;
use std::process::Command;

use agentor_git::{GitError, GitOperation};

use super::*;

#[test]
fn compares_the_explicit_commit_with_working_bytes_and_skips_completed_changes()
-> Result<(), Box<dyn Error>> {
    let fixture = Fixture::new()?;
    let files = ["pending", "completed", "unchanged"];
    for path in files {
        fs::write(fixture.repository.root().join(path), "baseline\n")?;
    }
    let commit = fixture.commit()?;
    let paths = files
        .map(SnapshotPath::new)
        .into_iter()
        .collect::<Result<Vec<_>, _>>()?;

    fs::write(fixture.repository.root().join("pending"), "later commit\n")?;
    fixture.commit()?;
    fs::write(fixture.repository.root().join("pending"), "staged\n")?;
    git(fixture.repository.root(), &["add", "--", "pending"])?;
    fs::write(fixture.repository.root().join("pending"), "working\n")?;
    fs::write(
        fixture.repository.root().join("completed"),
        "already copied\n",
    )?;
    fs::write(fixture.checkout.join("pending"), "baseline\n")?;
    fs::write(fixture.checkout.join("completed"), "already copied\n")?;
    fs::write(fixture.checkout.join("unchanged"), "baseline\n")?;
    let index = fixture.repository.git_dir().join("index");
    let index_before = fs::read(&index)?;

    assert_eq!(fixture.check(&commit, &paths)?, 1);
    assert_eq!(fs::read(&index)?, index_before);
    assert_eq!(
        fs::read(fixture.repository.root().join("pending"))?,
        b"working\n"
    );
    assert_eq!(fs::read(fixture.checkout.join("pending"))?, b"baseline\n");
    assert!(!fixture.checkout.join(".git").exists());

    fs::write(fixture.checkout.join("unchanged"), "checkout drift\n")?;
    assert!(matches!(
        fixture.check(&commit, &paths),
        Err(GitStartupCheckError::Transfer(StrictTransferError::Conflict { path }))
            if path.as_str() == "unchanged"
    ));
    Ok(())
}

#[test]
fn prepared_plan_keeps_the_canonical_root_and_exact_pending_bytes() -> Result<(), Box<dyn Error>> {
    let fixture = Fixture::new()?;
    let file = "file";
    let source = fixture.repository.root().join(file);
    let target = fixture.checkout.join(file);
    fs::write(&source, b"baseline\n")?;
    let commit = fixture.commit()?;
    fs::write(&target, b"baseline\n")?;
    fs::write(&source, b"working\n")?;

    let plan = prepare(
        &fixture.repository,
        &commit,
        &fixture.checkout.join("..").join("checkout"),
        &[SnapshotPath::new(file)?],
    )?;
    assert_eq!(fs::read(&target)?, b"baseline\n");
    fs::write(&target, b"later target\n")?;
    fs::write(&source, b"later source\n")?;

    let (root, differences, limit) = plan.publication();
    assert_eq!(root.as_path(), fixture.checkout.canonicalize()?);
    assert_eq!(limit, MAX_SNAPSHOT_BYTES);
    assert_eq!(
        differences.collect::<Vec<_>>(),
        [SnapshotDifference {
            path: &SnapshotPath::new(file)?,
            transition: SnapshotTransition::Modify {
                before: b"baseline\n",
                after: b"working\n",
            },
        }]
    );
    Ok(())
}

#[test]
fn captures_the_source_before_the_checkout_exists() -> Result<(), Box<dyn Error>> {
    let fixture = Fixture::new()?;
    let source = fixture.repository.root().join("pending");
    fs::write(&source, b"baseline\n")?;
    fs::write(fixture.repository.root().join("unchanged"), b"baseline\n")?;
    let commit = fixture.commit()?;
    fs::write(&source, b"captured working bytes\n")?;
    let pending = SnapshotPath::new("pending")?;
    let paths = [pending.clone(), SnapshotPath::new("unchanged")?];
    let target = fixture.checkout.join("not-yet-created");
    let captured = capture_startup_source(&fixture.repository, &commit, &paths)?;
    assert!(!target.exists());

    fs::write(&source, b"later working bytes\0")?;
    fs::create_dir(&target)?;
    fs::write(target.join("pending"), b"baseline\n")?;
    fs::write(target.join("unchanged"), b"checkout drift\n")?;
    assert!(matches!(
        captured.prepare_checkout(&target),
        Err(GitStartupCheckError::Transfer(StrictTransferError::Conflict { path }))
            if path == paths[1]
    ));
    fs::write(target.join("unchanged"), b"baseline\n")?;
    let plan = captured.prepare_checkout(&target)?;
    let (_, differences, _) = plan.publication();
    assert_eq!(
        differences.collect::<Vec<_>>(),
        [SnapshotDifference {
            path: &pending,
            transition: SnapshotTransition::Modify {
                before: b"baseline\n",
                after: b"captured working bytes\n",
            },
        }]
    );
    assert_eq!(fs::read(target.join("pending"))?, b"baseline\n");
    Ok(())
}

#[test]
fn publication_rejects_pending_creation_deletion_and_binary_edits() -> Result<(), Box<dyn Error>> {
    let fixture = Fixture::new()?;
    for path in ["deleted", "binary"] {
        fs::write(fixture.repository.root().join(path), b"original\n")?;
        fs::write(fixture.checkout.join(path), b"original\n")?;
    }
    let commit = fixture.commit()?;
    fs::remove_file(fixture.repository.root().join("deleted"))?;
    fs::write(fixture.repository.root().join("new"), b"")?;
    fs::write(fixture.repository.root().join("binary"), b"new\0bytes")?;

    assert!(matches!(
        fixture.check(&commit, &[SnapshotPath::new("new")?]),
        Err(GitStartupCheckError::Publication(
            SnapshotPublicationPreflightError::Create { .. }
        ))
    ));
    assert!(matches!(
        fixture.check(&commit, &[SnapshotPath::new("deleted")?]),
        Err(GitStartupCheckError::Publication(
            SnapshotPublicationPreflightError::Delete { .. }
        ))
    ));
    assert!(matches!(
        fixture.check(&commit, &[SnapshotPath::new("binary")?]),
        Err(GitStartupCheckError::Publication(
            SnapshotPublicationPreflightError::InvalidModify { .. }
        ))
    ));
    assert!(!fixture.checkout.join("new").exists());
    assert_eq!(fs::read(fixture.checkout.join("deleted"))?, b"original\n");
    assert_eq!(fs::read(fixture.checkout.join("binary"))?, b"original\n");

    fs::write(fixture.checkout.join("new"), b"")?;
    fs::remove_file(fixture.checkout.join("deleted"))?;
    fs::write(fixture.checkout.join("binary"), b"new\0bytes")?;
    let new = [SnapshotPath::new("new")?];
    let deleted = [SnapshotPath::new("deleted")?];
    let binary = [SnapshotPath::new("binary")?];
    for paths in [&new, &deleted, &binary] {
        assert_eq!(fixture.check(&commit, paths)?, 0);
    }
    let capture = |paths| capture_startup_source(&fixture.repository, &commit, paths);
    assert!(matches!(
        capture(&new),
        Err(GitStartupCheckError::Publication(
            SnapshotPublicationPreflightError::Create { .. }
        ))
    ));
    assert!(matches!(
        capture(&deleted),
        Err(GitStartupCheckError::Publication(
            SnapshotPublicationPreflightError::Delete { .. }
        ))
    ));
    assert!(matches!(
        capture(&binary),
        Err(GitStartupCheckError::Publication(
            SnapshotPublicationPreflightError::InvalidModify { .. }
        ))
    ));
    Ok(())
}

#[test]
fn refuses_committed_executable_even_when_the_bytes_match() -> Result<(), Box<dyn Error>> {
    let fixture = Fixture::new()?;
    let path = "program";
    for root in [fixture.repository.root(), &fixture.checkout] {
        fs::write(root.join(path), b"contents\n")?;
    }
    git(fixture.repository.root(), &["add", "--", path])?;
    git(
        fixture.repository.root(),
        &["update-index", "--chmod=+x", "--", path],
    )?;
    let commit = fixture.commit_index()?;
    assert!(matches!(
        fixture.check(&commit, &[SnapshotPath::new(path)?]),
        Err(GitStartupCheckError::ExecutableCommitFile { path }) if path.as_str() == "program"
    ));
    Ok(())
}

#[test]
fn enforces_independent_aggregate_limits_for_all_three_snapshots() -> Result<(), Box<dyn Error>> {
    let fixture = Fixture::new()?;
    let paths = [SnapshotPath::new("a")?, SnapshotPath::new("b")?];
    let large = vec![b'x'; MAX_SNAPSHOT_BYTES / 2 + 1];
    for path in &paths {
        fs::write(fixture.repository.root().join(path.as_path()), &large)?;
    }
    let large_commit = fixture.commit()?;
    assert!(matches!(
        fixture.check(&large_commit, &paths),
        Err(GitStartupCheckError::SourceCapture(SnapshotCaptureError::TooLarge { path, .. }))
            if path == paths[1]
    ));

    for path in &paths {
        fs::write(fixture.repository.root().join(path.as_path()), b"small\n")?;
        fs::write(fixture.checkout.join(path.as_path()), &large)?;
    }
    let small_commit = fixture.commit()?;
    let remaining = MAX_SNAPSHOT_BYTES - large.len();
    assert!(matches!(
        fixture.check(&large_commit, &paths),
        Err(GitStartupCheckError::CommitRead { path, diagnostic })
            if path == paths[1] && diagnostic.contains(&format!("{remaining}-byte limit"))
    ));
    assert!(matches!(
        fixture.check(&small_commit, &paths),
        Err(GitStartupCheckError::CheckoutCapture(SnapshotCaptureError::TooLarge { path, .. }))
            if path == paths[1]
    ));
    Ok(())
}

#[test]
fn commit_git_diagnostics_discard_raw_stderr() -> Result<(), Box<dyn Error>> {
    let exit_status = Command::new("git").arg("--version").output()?.status;
    let diagnostic = commit_diagnostic(ReadCommitFileError::Git(GitError::Failed {
        operation: GitOperation::ReadCommitBlob,
        directory: PathBuf::from("directory\n"),
        exit_status,
        stderr: "private contents\n\x1b".into(),
    }));
    let error = GitStartupCheckError::CommitRead {
        path: SnapshotPath::new("file")?,
        diagnostic,
    };
    assert!(error.to_string().contains("read the committed blob"));
    assert!(!error.to_string().contains(['\n', '\x1b']));
    assert!(!format!("{error:?}").contains("private contents"));
    Ok(())
}

struct Fixture {
    _directory: tempfile::TempDir,
    repository: Repository,
    checkout: PathBuf,
}

impl Fixture {
    fn new() -> Result<Self, Box<dyn Error>> {
        let directory = tempfile::tempdir()?;
        let source = directory.path().join("source");
        let checkout = directory.path().join("checkout");
        fs::create_dir(&source)?;
        fs::create_dir(&checkout)?;
        git(&source, &["init", "--quiet"])?;
        let repository = Repository::discover(&source)?
            .ok_or_else(|| io::Error::other("fixture Git repository not found"))?;
        Ok(Self {
            _directory: directory,
            repository,
            checkout,
        })
    }

    fn commit(&self) -> Result<CommitOid, Box<dyn Error>> {
        git(self.repository.root(), &["add", "--all"])?;
        self.commit_index()
    }

    fn commit_index(&self) -> Result<CommitOid, Box<dyn Error>> {
        git(self.repository.root(), &["commit", "--quiet", "-m", "test"])?;
        Ok(git(self.repository.root(), &["rev-parse", "HEAD"])?
            .trim()
            .parse()?)
    }

    fn check(
        &self,
        commit: &CommitOid,
        paths: &[SnapshotPath],
    ) -> Result<usize, GitStartupCheckError> {
        check(&self.repository, commit, &self.checkout, paths)
    }
}

fn git(directory: &Path, args: &[&str]) -> Result<String, Box<dyn Error>> {
    let output = Command::new("git")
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
        .output()?;
    assert!(
        output.status.success(),
        "git {args:?}: {:?}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(String::from_utf8(output.stdout)?)
}
