use std::{error::Error, io};

use agentor_git::{CommitOid, GitError, Repository};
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
    open_repository: impl FnOnce() -> Result<Repository, E> + Send + 'static,
    name: &str,
    args: Value,
) -> Result<Value, Box<dyn Error>>
where
    E: From<GitError> + Error + Send + 'static,
{
    enum Read {
        Status,
        Diff(bool),
        Log(u32),
        Show(CommitOid),
        Worktrees,
    }
    let read = match name {
        "git_diff" => Read::Diff(super::decode::<Diff>(args)?.staged),
        "git_log" => {
            let count = super::decode::<Log>(args)?.count;
            if !(1..=100).contains(&count) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "git_log requires a count between 1 and 100",
                )
                .into());
            }
            Read::Log(count)
        }
        "git_show" => Read::Show(super::decode::<Show>(args)?.commit.parse()?),
        "git_status" | "git_worktrees" => {
            let _: Empty = super::decode(args)?;
            if name == "git_status" {
                Read::Status
            } else {
                Read::Worktrees
            }
        }
        _ => return Err(io::Error::new(io::ErrorKind::InvalidInput, "unknown tool").into()),
    };
    let bytes = tokio::task::spawn_blocking(move || -> Result<_, E> {
        let repository = open_repository()?;
        let limit = 64 * 1024;
        Ok(match read {
            Read::Status => repository.status_text(limit)?,
            Read::Diff(staged) => repository.diff_text(staged, limit)?,
            Read::Log(count) => repository.log_text(count, limit)?,
            Read::Show(commit) => repository.show_text(&commit, limit)?,
            Read::Worktrees => repository.worktrees_text(limit)?,
        })
    })
    .await??;
    Ok(json!({"text":String::from_utf8_lossy(&bytes)}))
}
