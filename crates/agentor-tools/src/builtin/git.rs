use std::{error::Error, io};

use agentor_git::{CancellationToken, GitError, GitRead, Repository};
use serde::Deserialize;
use serde_json::{Value, json};

pub fn definitions() -> [Value; 5] {
    [
        super::path_definition(
            "git_status",
            "Read working tree and index status in Git porcelain format.",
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
    use std::time::Duration;
    use tokio::sync::oneshot;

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
