use std::{error::Error, io};

use agentor_git::{CancellationToken, GitError, GitRead, Repository, RepositoryPath};
use serde::Deserialize;
use serde_json::{Value, json};

const DEFAULT_PAGE_BYTES: usize = 16 * 1024;
const MAX_PAGE_BYTES: usize = 64 * 1024;
const MIN_PAGE_BYTES: usize = 4;

pub fn definitions() -> [Value; 5] {
    let paths = json!({"type":"array","items":{"type":"string"},"description":"Literal paths relative to the Git worktree root; directories include descendants."});
    [
        definition(
            "git_status",
            "Read staged, unstaged, and untracked changes as Git porcelain v2.",
            &[],
            json!({}),
        ),
        definition(
            "git_diff",
            "Read an unstaged or staged Git diff. Use paths to narrow it or summary for a diffstat without the patch.",
            &[],
            json!({
                "staged":{"type":"boolean"},"paths":paths,"summary":{"type":"boolean"}
            }),
        ),
        definition(
            "git_log",
            "Read recent commits from HEAD.",
            &["count"],
            json!({"count":{"type":"integer","minimum":1,"maximum":100}}),
        ),
        definition(
            "git_show",
            "Show a commit by full Git object ID, optionally narrowing the patch to paths.",
            &["commit"],
            json!({
                "commit":{"type":"string"}, "paths":paths
            }),
        ),
        definition(
            "git_worktrees",
            "List registered local Git worktrees.",
            &[],
            json!({}),
        ),
    ]
}

fn definition(name: &str, description: &str, required: &[&str], mut properties: Value) -> Value {
    properties["offset"] = json!({"type":"integer","minimum":0});
    properties["bytes"] = json!({"type":"integer","minimum":MIN_PAGE_BYTES,"maximum":MAX_PAGE_BYTES,"default":DEFAULT_PAGE_BYTES});
    json!({
        "name":name,
        "description":format!("{description} For more output, pass next_offset as offset (Git output bytes) with the same query. Each page reruns Git; results can shift if the repository changes."),
        "parameters":{"type":"object","required":required,"additionalProperties":false,"properties":properties}
    })
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Empty {}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Diff {
    #[serde(default)]
    staged: bool,
    #[serde(default)]
    paths: Vec<String>,
    #[serde(default)]
    summary: bool,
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
    #[serde(default)]
    paths: Vec<String>,
}

fn take_page(args: &mut Value) -> io::Result<(u64, usize)> {
    let fields = args.as_object_mut().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "expected a Git arguments object",
        )
    })?;
    let offset = fields
        .remove("offset")
        .map_or(Some(0), |value| value.as_u64())
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "offset must be a nonnegative integer",
            )
        })?;
    let bytes = fields
        .remove("bytes")
        .map_or(Some(DEFAULT_PAGE_BYTES as u64), |value| value.as_u64())
        .filter(|bytes| (MIN_PAGE_BYTES as u64..=MAX_PAGE_BYTES as u64).contains(bytes))
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("bytes must be an integer between {MIN_PAGE_BYTES} and {MAX_PAGE_BYTES}"),
            )
        })?;
    Ok((offset, bytes as usize))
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
    mut args: Value,
    cancellation: &CancellationToken,
) -> Result<Value, Box<dyn Error>>
where
    E: From<GitError> + Error + Send + 'static,
{
    let (offset, limit) = take_page(&mut args)?;
    let (read, paths, summary) = match name {
        "git_diff" => {
            let input: Diff = super::decode(args)?;
            (
                GitRead::Diff {
                    staged: input.staged,
                },
                input.paths,
                input.summary,
            )
        }
        "git_log" => {
            let count = super::decode::<Log>(args)?.count;
            if !(1..=100).contains(&count) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "git_log requires a count between 1 and 100",
                )
                .into());
            }
            (GitRead::Log { count }, Vec::new(), false)
        }
        "git_show" => {
            let input: Show = super::decode(args)?;
            (GitRead::Show(input.commit.parse()?), input.paths, false)
        }
        "git_status" | "git_worktrees" => {
            let _: Empty = super::decode(args)?;
            let read = if name == "git_status" {
                GitRead::Status
            } else {
                GitRead::Worktrees
            };
            (read, Vec::new(), false)
        }
        _ => return Err(io::Error::new(io::ErrorKind::InvalidInput, "unknown tool").into()),
    };
    let paths = paths
        .into_iter()
        .map(RepositoryPath::new)
        .collect::<Result<Vec<_>, _>>()?;
    // Await the worker through cancellation so the host observes process cleanup.
    // An unexpected drop of the tool future also signals the worker.
    let stop = cancellation.child_token();
    let _guard = stop.clone().drop_guard();
    let (bytes, _) = tokio::task::spawn_blocking(move || -> Result<_, E> {
        let repository = open_repository(&stop)?;
        // Look ahead far enough to recognize a UTF-8 character crossing the boundary.
        Ok(repository.read_text_window(read, &paths, summary, offset, limit + 3, &stop)?)
    })
    .await??;
    let end = page_end(&bytes, limit);
    let mut result = json!({"text":String::from_utf8_lossy(&bytes[..end])});
    if end < bytes.len() {
        result["next_offset"] = json!(offset + end as u64);
    }
    Ok(result)
}

// Match from_utf8_lossy's grouping of invalid bytes too, so concatenating pages
// yields the same text as decoding Git's full output.
fn page_end(bytes: &[u8], limit: usize) -> usize {
    if bytes.len() <= limit {
        return bytes.len();
    }
    let mut pos = 0;
    for chunk in bytes.utf8_chunks() {
        let valid = chunk.valid();
        if pos + valid.len() >= limit {
            return pos + valid.floor_char_boundary(limit - pos);
        }
        pos += valid.len();
        if pos + chunk.invalid().len() > limit {
            return pos;
        }
        pos += chunk.invalid().len();
    }
    limit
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
        assert!(definition["parameters"]["properties"].get("path").is_none());
        assert_eq!(definition["parameters"]["required"], json!([]));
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

    async fn read(repo: &Repository, name: &str, args: Value) -> Result<Value, Box<dyn Error>> {
        let repo = repo.clone();
        invoke::<GitError>(move |_| Ok(repo), name, args, &CancellationToken::new()).await
    }

    #[tokio::test]
    async fn diff_and_show_page_large_patches_and_accept_literal_filters()
    -> Result<(), Box<dyn Error>> {
        let temp = tempfile::tempdir()?;
        let dir = temp.path();
        git(dir, &["init", "--initial-branch=main", "--template="])?;
        fs::write(dir.join("entry[1].txt"), "original\n")?;
        fs::write(dir.join("entry1.txt"), "baseline\n")?;
        git(dir, &["add", "."])?;
        git(dir, &["commit", "-m", "base"])?;
        fs::write(dir.join("entry[1].txt"), "🦀".repeat(20_000) + "\n")?;
        fs::write(dir.join("entry1.txt"), "other edit\n")?;
        git(dir, &["add", "."])?;
        let repo = Repository::discover(dir)?.ok_or("missing repository")?;

        let small_text = repo.status_text(64 * 1024)?;
        assert_eq!(
            read(&repo, "git_status", json!({})).await?,
            json!({"text": String::from_utf8_lossy(&small_text)})
        );
        let summary = read(
            &repo,
            "git_diff",
            json!({"staged":true,"summary":true,"paths":["entry[1].txt"]}),
        )
        .await?;
        let text = summary["text"].as_str().ok_or("missing summary")?;
        assert!(
            text.contains("entry[1].txt") && text.contains("1 file changed"),
            "{text}"
        );
        assert!(
            !text.contains("entry1.txt") && !text.contains("diff --git"),
            "{text}"
        );
        let staged = repo.diff_text(true, 128 * 1024)?;
        assert_paged(&repo, "git_diff", json!({"staged":true}), &staged).await?;

        git(dir, &["commit", "-m", "large change"])?;
        let log = read(&repo, "git_log", json!({"count":1})).await?;
        let commit = log["text"]
            .as_str()
            .and_then(|line| line.split_whitespace().next())
            .ok_or("missing commit")?;
        let full_show = repo.show_text(&commit.parse()?, 128 * 1024)?;
        assert_paged(&repo, "git_show", json!({"commit":commit}), &full_show).await?;
        let filtered = read(
            &repo,
            "git_show",
            json!({"commit":commit,"paths":["entry1.txt"]}),
        )
        .await?;
        let text = filtered["text"].as_str().ok_or("missing show text")?;
        assert!(
            text.contains("large change") && text.contains("other edit"),
            "{text}"
        );
        assert!(
            !text.contains("entry[1].txt") && filtered.get("next_offset").is_none(),
            "{text}"
        );
        Ok(())
    }

    async fn assert_paged(
        repo: &Repository,
        name: &str,
        mut args: Value,
        expected: &[u8],
    ) -> Result<(), Box<dyn Error>> {
        assert!(expected.len() > 64 * 1024);
        let mut text = String::new();
        let mut offset = 0;
        for _ in 0..10 {
            let result = read(repo, name, args.clone()).await?;
            let page = result["text"].as_str().ok_or("missing page text")?;
            assert!(page.len() <= DEFAULT_PAGE_BYTES);
            text.push_str(page);
            let Some(next) = result["next_offset"].as_u64() else {
                assert_eq!(text, String::from_utf8_lossy(expected));
                return Ok(());
            };
            assert_eq!(next - offset, page.len() as u64);
            assert!(next > offset);
            offset = next;
            args["offset"] = json!(next);
        }
        Err("Git pagination did not reach EOF".into())
    }

    #[tokio::test]
    async fn status_log_and_worktrees_support_explicit_pages() -> Result<(), Box<dyn Error>> {
        let temp = tempfile::tempdir()?;
        let dir = temp.path();
        git(dir, &["init", "--initial-branch=main", "--template="])?;
        git(dir, &["commit", "--allow-empty", "-m", "base"])?;
        let repo = Repository::discover(dir)?.ok_or("missing repository")?;
        for (name, mut args) in [
            ("git_status", json!({})),
            ("git_log", json!({"count":1})),
            ("git_worktrees", json!({})),
        ] {
            let full = read(&repo, name, args.clone()).await?;
            let text = full["text"].as_str().ok_or("missing full text")?;
            assert!(text.len() > 4);
            args["bytes"] = json!(4);
            assert_eq!(
                read(&repo, name, args.clone()).await?,
                json!({"text": &text[..4], "next_offset": 4})
            );
            args["offset"] = json!(text.len() - 4);
            assert_eq!(
                read(&repo, name, args.clone()).await?,
                json!({"text": &text[text.len() - 4..]})
            );
            args["offset"] = json!(u64::MAX);
            assert_eq!(read(&repo, name, args).await?, json!({"text":""}));
        }
        Ok(())
    }

    #[tokio::test]
    async fn invalid_paging_and_path_inputs_do_not_open_git() {
        for args in [
            json!({"bytes":0}),
            json!({"bytes":null}),
            json!({"bytes":MAX_PAGE_BYTES+1}),
            json!({"offset":-1}),
            json!({"paths":["../elsewhere"]}),
        ] {
            assert!(
                invoke::<GitError>(
                    |_| panic!("invalid arguments must not open a repository"),
                    "git_diff",
                    args,
                    &CancellationToken::new(),
                )
                .await
                .is_err()
            );
        }
    }

    #[test]
    fn paging_preserves_lossy_utf8_conversion() {
        let bytes = b"abc\xf0\x9f\xa6\x80\xe2\x82x\xf0\x9f\xa6";
        for limit in MIN_PAGE_BYTES..=bytes.len() {
            let mut offset = 0;
            let mut decoded = String::new();
            while offset < bytes.len() {
                let window = &bytes[offset..bytes.len().min(offset + limit + 3)];
                let end = page_end(window, limit);
                assert!((1..=limit).contains(&end));
                decoded.push_str(&String::from_utf8_lossy(&window[..end]));
                offset += end;
            }
            assert_eq!(decoded, String::from_utf8_lossy(bytes));
        }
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
