use std::error::Error;
use std::fs;
use std::path::Path;
use std::process::Command;

use agentor_git::{CommitOid, Repository};
use agentor_runtime::git_startup_apply::prepare_worktree;
use agentor_runtime::snapshot_preview::{SnapshotBaseline, SnapshotTransferMode};
use agentor_workspace::SnapshotPath;

#[test]
fn publishes_from_initialized_git_worktree_without_touching_the_source_index()
-> Result<(), Box<dyn Error>> {
    let directory = tempfile::tempdir()?;
    let source = directory.path().join("source");
    fs::create_dir(&source)?;
    git(&source, &["init", "--quiet"])?;
    git(&source, &["config", "core.autocrlf", "false"])?;
    let file = source.join("file");
    fs::write(&file, b"commit header\nold body\nseparator\nold footer\n")?;
    git(&source, &["add", "--", "file"])?;
    git(&source, &["commit", "--quiet", "-m", "base"])?;
    let commit = git(&source, &["rev-parse", "HEAD"])?.trim().parse()?;

    fs::write(&file, b"staged header\nold body\nseparator\nold footer\n")?;
    git(&source, &["add", "--", "file"])?;
    let initial = b"working header\nold body\nseparator\nold footer\n";
    fs::write(&file, initial)?;
    let repository = Repository::discover(&source)?.ok_or("expected a Git repository")?;
    let index = repository.git_dir().join("index");
    let index_before = fs::read(&index)?;

    let paths = [SnapshotPath::new("file")?];
    let (checkout, count) = prepare_worktree(
        &repository,
        &commit,
        &directory.path().join("agent"),
        &paths,
    )?;
    assert_eq!(count, 1);
    let agent_file = checkout.join("file");
    assert_eq!(fs::read(&agent_file)?, initial);
    let baseline = SnapshotBaseline::capture(&checkout, &paths)?;

    fs::write(
        &agent_file,
        b"working header\nagent body\nseparator\nold footer\n",
    )?;
    fs::write(&file, b"working header\nold body\nseparator\nIDE footer\n")?;
    let prepare = || baseline.prepare(&source, SnapshotTransferMode::AutoMerge);
    assert_eq!(prepare()?.publish()?, paths);
    assert_eq!(
        fs::read(&file)?,
        b"working header\nagent body\nseparator\nIDE footer\n"
    );
    assert!(prepare()?.publish()?.is_empty());
    assert_eq!(fs::read(index)?, index_before);
    let head: CommitOid = git(&source, &["rev-parse", "HEAD"])?.trim().parse()?;
    assert_eq!(head, commit);
    Ok(())
}

fn git(root: &Path, arguments: &[&str]) -> Result<String, Box<dyn Error>> {
    let output = Command::new("git")
        .current_dir(root)
        .env("GIT_CONFIG_GLOBAL", root.join("missing-global-config"))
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
        .args(arguments)
        .output()?;
    assert!(
        output.status.success(),
        "git {arguments:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(String::from_utf8(output.stdout)?)
}
