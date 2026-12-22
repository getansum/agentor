//! Shared helpers for crate tests: an isolated diagnostics directory per test.
use std::{fs, io, path::Path};

pub(crate) fn with_dir(test: impl FnOnce(&Path) -> io::Result<()>) -> io::Result<()> {
    let id = getrandom::u64().map_err(|_| io::Error::other("test directory id"))?;
    let dir = std::env::temp_dir().join(format!("agentor-diagnostics-{id}"));
    fs::create_dir(&dir)?;
    let result = test(&dir);
    // Always clean up, even when the test failed.
    let cleaned = crate::clear(&dir).and_then(|()| fs::remove_dir(dir));
    result.and(cleaned)
}
