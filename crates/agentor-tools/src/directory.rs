use std::{collections::BTreeMap, fs, io, path::Path};

use crate::{OutputLimits, Workspace, snapshot_publication::is_link};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DirectoryEntryKind {
    File,
    Directory,
    Link,
    Other,
}

pub struct DirectoryPage {
    pub entries: Vec<(String, DirectoryEntryKind)>,
    /// Pass this name as `after` to read the next page, if present.
    pub next_after: Option<String>,
}

impl Workspace {
    /// Returns `None` for a non-directory. Names are sorted and `after` is exclusive.
    pub fn read_directory(
        &self,
        path: &Path,
        after: Option<&str>,
    ) -> io::Result<Option<DirectoryPage>> {
        let path = self.resolve(path)?;
        if !fs::metadata(&path)?.is_dir() {
            return Ok(None);
        }
        let limits = OutputLimits::default();
        let mut entries = BTreeMap::new();
        let mut overflow = false;
        let relative = self.relative(&path)?;
        for entry in fs::read_dir(&path)? {
            let entry = entry?;
            if self.filtered(&entry.path())
                || self.hides_private_state()
                    && crate::is_private_state(&relative.join(entry.file_name()))
            {
                continue;
            }
            let name = entry.file_name().into_string().map_err(|_| {
                io::Error::new(io::ErrorKind::InvalidData, "non-UTF-8 directory entry name")
            })?;
            if after.is_some_and(|after| name.as_str() <= after) {
                continue;
            }
            let metadata = entry.metadata()?;
            let kind = if is_link(&metadata) {
                DirectoryEntryKind::Link
            } else if metadata.is_dir() {
                DirectoryEntryKind::Directory
            } else if metadata.is_file() {
                DirectoryEntryKind::File
            } else {
                DirectoryEntryKind::Other
            };
            entries.insert(name, kind);
            if entries.len() > limits.max_items {
                entries.pop_last();
                overflow = true;
            }
        }
        let mut remaining = limits.max_bytes;
        let mut page = Vec::with_capacity(entries.len());
        for (name, kind) in entries {
            if name.len() > remaining && !page.is_empty() {
                overflow = true;
                break;
            }
            remaining = remaining.saturating_sub(name.len());
            page.push((name, kind));
        }
        let next_after = page
            .last()
            .filter(|_| overflow)
            .map(|(name, _)| name.clone());
        Ok(Some(DirectoryPage {
            entries: page,
            next_after,
        }))
    }
}
