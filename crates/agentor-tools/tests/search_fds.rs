#![cfg(any(target_os = "linux", target_os = "macos"))]

use agentor_tools::{GrepOptions, SearchOptions, Workspace};
use std::{fs, io, process::Command, sync::Barrier, thread};

#[test]
fn parallel_deep_search_under_low_fd_limit() -> io::Result<()> {
    const CHILD: &str = "AGENTOR_TEST_SEARCH_LOW_FD_CHILD";
    if std::env::var_os(CHILD).is_none() {
        // Change the limit only in a subprocess, not in the cargo test runner.
        let output = Command::new("/bin/sh")
            .args(["-c", "ulimit -S -n 48 && exec \"$@\"", "search-fds"])
            .arg(std::env::current_exe()?)
            .args([
                "--exact",
                "parallel_deep_search_under_low_fd_limit",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .env("RAYON_NUM_THREADS", "4")
            .output()?;
        assert!(
            output.status.success(),
            "low-FD child failed:\n{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        );
        return Ok(());
    }

    let root = tempfile::tempdir()?;
    let mut leaf = root.path().to_path_buf();
    for _ in 0..56 {
        // A pending entry keeps every parent frame alive while finding the leaf.
        fs::write(leaf.join("z.txt"), "other\n")?;
        leaf.push("a");
        fs::create_dir(&leaf)?;
    }
    fs::write(leaf.join("hit.rs"), "found\n")?;
    let workspace = Workspace::new(root.path())?;
    let ready = Barrier::new(4);
    thread::scope(|scope| {
        let workers: Vec<_> = (0..4)
            .map(|_| {
                scope.spawn(|| -> io::Result<()> {
                    ready.wait();
                    let files = workspace.glob("**/*.rs", SearchOptions::default())?;
                    assert_eq!(files.items.len(), 1);
                    let matches = workspace.grep("found", GrepOptions::default())?;
                    assert_eq!(matches.items.len(), 1);
                    assert_eq!(matches.items[0].path, files.items[0]);
                    Ok(())
                })
            })
            .collect();
        for worker in workers {
            worker.join().expect("search worker panicked")?;
        }
        Ok(())
    })
}
