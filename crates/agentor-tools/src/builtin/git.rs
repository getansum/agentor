use std::{error::Error, io};

use agentor_git::{CancellationToken, GitError, GitRead, Repository};
use serde::Deserialize;
use serde_json::{Value, json};

pub fn definitions() -> [Value; 5] {
    [
        super::path_definition(
            "git_status",
            "Read staged, unstaged, and untracked changes in the session's current Git worktree. Takes no arguments and returns Git porcelain v2 status.",
            &[],
        ),
        json!({"name":"git_diff","description":"Read an unstaged or staged Git diff.","parameters":{
            "type":"object","additionalProperties":false,"properties":{"staged":{"type":"boolean"}}
        }}),
        json!({"name":"git_log","description":"Read recent commits from HEAD.","parameters":{
            "type":"object","required":["count"],"additionalProperties":false,"properties":{"count":{"type":"integer","minimum":1,"maximum":100}}
        }}),
        super::path_definition(
            "git_show",
            "Show a commit by full Git object ID.",
            &["commit"],
        ),
        super::path_definition("git_worktrees", "List registered local Git worktrees.", &[]),
    ]
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Empty {}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Diff {
    #[serde(default)]
    staged: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Log {
    count: u32,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Show {
    commit: String,
}

pub fn handles(name: &str) -> bool {
    matches!(
        name,
        "git_status" | "git_diff" | "git_log" | "git_show" | "git_worktrees"
    )
}

/// Read Git data from a repository opened by the host after authorizing Git use.
pub async fn invoke<E>(
    open_repository: impl FnOnce(&CancellationToken) -> Result<Repository, E> + Send + 'static,
    name: &str,
    args: Value,
    cancellation: &CancellationToken,
) -> Result<Value, Box<dyn Error>>
where
    E: From<GitError> + Error + Send + 'static,
{
    let read = match name {
        "git_diff" => GitRead::Diff {
            staged: super::decode::<Diff>(args)?.staged,
        },
        "git_log" => {
            let count = super::decode::<Log>(args)?.count;
            if !(1..=100).contains(&count) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "git_log requires a count between 1 and 100",
                )
                .into());
            }
            GitRead::Log { count }
        }
        "git_show" => GitRead::Show(super::decode::<Show>(args)?.commit.parse()?),
        "git_status" | "git_worktrees" => {
            let _: Empty = super::decode(args)?;
            if name == "git_status" {
                GitRead::Status
            } else {
                GitRead::Worktrees
            }
        }
        _ => return Err(io::Error::new(io::ErrorKind::InvalidInput, "unknown tool").into()),
    };
    // Await the worker through cancellation so the host observes process cleanup.
    // An unexpected drop of the tool future also signals the worker.
    let stop = cancellation.child_token();
    let _guard = stop.clone().drop_guard();
    let bytes = tokio::task::spawn_blocking(move || -> Result<_, E> {
        let repository = open_repository(&stop)?;
        Ok(repository.read_text(read, 64 * 1024, &stop)?)
    })
    .await??;
    Ok(json!({"text":String::from_utf8_lossy(&bytes)}))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, path::Path, process::Command, time::Duration};
    use tokio::sync::oneshot;

    fn git(directory: &Path, args: &[&str]) -> io::Result<()> {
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
            ])
            .args(args)
            .output()?;
        assert!(
            output.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        Ok(())
    }

    #[tokio::test]
    async fn git_status_reads_changes_in_the_linked_worktree() -> Result<(), Box<dyn Error>> {
        let temp = tempfile::tempdir()?;
        let main = temp.path().join("main");
        fs::create_dir(&main)?;
        git(&main, &["init", "--initial-branch=main", "--template="])?;
        fs::write(main.join("tracked.txt"), "baseline\n")?;
        git(&main, &["add", "tracked.txt"])?;
        git(&main, &["commit", "-m", "fixture"])?;
        git(&main, &["worktree", "add", "-b", "linked", "../linked"])?;
        fs::write(main.join("main-only.txt"), "not part of the session\n")?;

        let linked = temp.path().join("linked");
        fs::write(linked.join("staged.txt"), "in the index\n")?;
        git(&linked, &["add", "staged.txt"])?;
        fs::write(linked.join("tracked.txt"), "changed in the worktree\n")?;
        fs::create_dir(linked.join("nested"))?;
        fs::write(linked.join("nested/untracked.txt"), "untracked\n")?;

        let result = invoke(
            move |stop| {
                Repository::discover_with_cancellation(&linked, stop)?
                    .ok_or(GitError::NoWorkTree { directory: linked })
            },
            "git_status",
            json!({}),
            &CancellationToken::new(),
        )
        .await?;
        let text = result["text"].as_str().ok_or("missing status text")?;
        assert!(
            text.lines().any(|line| line == "# branch.head linked"),
            "{text}"
        );
        assert!(
            text.lines()
                .any(|line| line.starts_with("1 A. ") && line.ends_with(" staged.txt")),
            "{text}"
        );
        assert!(
            text.lines()
                .any(|line| line.starts_with("1 .M ") && line.ends_with(" tracked.txt")),
            "{text}"
        );
        assert!(
            text.lines().any(|line| line == "? nested/untracked.txt"),
            "{text}"
        );
        assert!(!text.contains("main-only.txt"), "{text}");
        Ok(())
    }

    #[tokio::test]
    async fn git_status_rejects_a_path_argument() -> Result<(), Box<dyn Error>> {
        let definition = definitions()
            .into_iter()
            .find(|definition| definition["name"] == "git_status")
            .ok_or("missing git_status definition")?;
        assert_eq!(
            definition["parameters"],
            json!({"type":"object","required":[],"additionalProperties":false,"properties":{}})
        );
        let result = invoke::<GitError>(
            |_| panic!("invalid arguments must not open a repository"),
            "git_status",
            json!({"path":"elsewhere"}),
            &CancellationToken::new(),
        )
        .await;
        assert!(
            matches!(result, Err(error) if error.downcast_ref::<io::Error>()
            .is_some_and(|error| error.kind() == io::ErrorKind::InvalidInput))
        );
        Ok(())
    }

    #[tokio::test]
    async fn git_cancellation_waits_for_discovery_cleanup() -> Result<(), Box<dyn Error>> {
        let token = CancellationToken::new();
        let (started, ready) = oneshot::channel();
        let (cleaned, mut cleanup) = oneshot::channel();
        let worker = invoke(
            move |stop| {
                let _ = started.send(());
                let cancelled = tokio::runtime::Handle::current().block_on(async {
                    tokio::time::timeout(Duration::from_secs(5), stop.cancelled()).await
                });
                let _ = cleaned.send(cancelled.is_ok());
                Err(GitError::NoWorkTree {
                    directory: "fixture".into(),
                })
            },
            "git_status",
            json!({}),
            &token,
        );
        let (result, _) = tokio::join!(worker, async {
            if ready.await.is_ok() {
                token.cancel();
            }
        });
        assert!(result.is_err());
        assert!(cleanup.try_recv()?);
        Ok(())
    }
}
