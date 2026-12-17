//! Keep an open directory capability across rotations. Projects may be untrusted.
use cap_fs_ext::{DirExt, FollowSymlinks, MetadataExt, OpenOptionsFollowExt, OpenOptionsSyncExt};
use cap_std::{
    ambient_authority,
    fs::{Dir, OpenOptions},
};
use std::{fs::File, io, path::Path};

pub struct ProjectLogs(Dir);

impl ProjectLogs {
    /// Use exactly the same root and ignored local directory as the session store.
    pub fn prepare(directory: &Path) -> super::Result<Self> {
        let root = super::workspace(directory, false)?;
        super::ensure_directory(&super::prepare_local_directory(&root)?.join("logs"))?;
        let mut dir = Dir::open_ambient_dir(root.as_path(), ambient_authority())?;
        for name in [".agentor", "local", "logs"] {
            dir = dir.open_dir_nofollow(name)?;
        }
        Ok(Self(dir))
    }

    /// Append only to a regular, unlinked project log. Recheck every day.
    pub fn open_day(&self, day: &str) -> io::Result<File> {
        let name = format!("agentor.{day}.jsonl");
        if !daily(&name) {
            return Err(io::Error::other("invalid log date"));
        }
        let mut options = OpenOptions::new();
        options
            .create(true)
            .append(true)
            .follow(FollowSymlinks::No)
            .nonblock(true);
        let file = self.0.open_with(&name, &options)?;
        let meta = file.metadata()?;
        if !meta.is_file() || meta.nlink() != 1 {
            return Err(io::Error::other(
                "expected a regular project log with one link",
            ));
        }
        let mut earlier = self
            .0
            .entries()?
            .filter_map(Result::ok)
            .filter(|e| e.file_type().is_ok_and(|kind| kind.is_file()))
            .filter_map(|e| e.file_name().into_string().ok())
            .filter(|entry| entry < &name && daily(entry))
            .collect::<Vec<_>>();
        earlier.sort_unstable();
        for old in earlier.into_iter().rev().skip(13) {
            let _ = self.0.remove_file(old);
        }
        Ok(file.into_std())
    }
}

fn daily(name: &str) -> bool {
    name.strip_prefix("agentor.")
        .and_then(|s| s.strip_suffix(".jsonl"))
        .is_some_and(|s| {
            s.len() == 10
                && s.bytes().enumerate().all(|(i, b)| {
                    if matches!(i, 4 | 7) {
                        b == b'-'
                    } else {
                        b.is_ascii_digit()
                    }
                })
        })
}

#[test]
fn rotation_rejects_linked_files_and_keeps_other_logs() -> super::Result<()> {
    let temp = tempfile::tempdir()?;
    let logs = ProjectLogs::prepare(temp.path())?;
    let dir = temp.path().join(".agentor/local/logs");
    let unrelated = dir.join("agentor.other.jsonl");
    std::fs::write(&unrelated, "private")?;
    for i in 1..=15 {
        logs.open_day(&format!("2026-01-{i:02}"))?;
    }
    assert!(!dir.join("agentor.2026-01-01.jsonl").exists());
    std::fs::hard_link(&unrelated, dir.join("agentor.2026-01-16.jsonl"))?;
    assert!(logs.open_day("2026-01-16").is_err());
    assert_eq!(std::fs::read_to_string(unrelated)?, "private");
    Ok(())
}
