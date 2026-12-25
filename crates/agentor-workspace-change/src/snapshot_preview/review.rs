//! Inspect frozen bytes, never a live worker directory. A resolution is valid
//! for one conflicting triple only. Publication rechecks the destination again.
use super::{FrozenSnapshot, PendingModification, SnapshotPath, Workspace};
use agentor_tools::{MergeSnapshots, builtin::delegation::Resolution, merge_text};
use agentor_workspace::{SnapshotChange, SnapshotEntry, SnapshotPlan, WorkspaceRoot};
use serde_json::{Value, json};
use std::time::Duration;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

const PAGE_BYTES: usize = 16 * 1024;
/// Past this the rest of a file is shown as replaced instead of being aligned.
const DIFF_TIME: Duration = Duration::from_secs(5);

/// One file section of a unified diff. An absent version is `/dev/null`.
fn append_diff(
    out: &mut String,
    path: &str,
    (old_name, old): (&str, Option<&str>),
    (new_name, new): (&str, Option<&str>),
) {
    for (marker, name, text) in [("---", old_name, old), ("+++", new_name, new)] {
        let name = text.map_or("/dev/null".into(), |_| format!("{name}/{path}"));
        out.push_str(&format!("{marker} {name}\n"));
    }
    let diff = similar::TextDiff::configure()
        .timeout(DIFF_TIME)
        .diff_lines(old.unwrap_or_default(), new.unwrap_or_default());
    out.push_str(&diff.unified_diff().context_radius(3).to_string());
}

/// Whole lines of `text` from byte `offset`, and where the next page starts. Only a
/// line longer than a page is split.
fn page(text: &str, offset: usize) -> (&str, Option<usize>) {
    let rest = &text[text.ceil_char_boundary(offset.min(text.len()))..];
    if rest.len() <= PAGE_BYTES {
        return (rest, None);
    }
    let window = &rest[..rest.floor_char_boundary(PAGE_BYTES)];
    let end = window.rfind('\n').map_or(window.len(), |line| line + 1);
    (&rest[..end], Some(text.len() - rest.len() + end))
}

fn revision(path: &str, versions: [Option<&[u8]>; 3]) -> String {
    let mut hash = blake3::Hasher::new();
    hash.update(path.as_bytes());
    hash.update(&[0]);
    for bytes in versions {
        if let Some(bytes) = bytes {
            hash.update(&[1]);
            hash.update(blake3::hash(bytes).as_bytes());
        } else {
            hash.update(&[0]);
        }
    }
    hash.finalize().to_hex().to_string()
}

impl FrozenSnapshot {
    /// A page of the unified diff from the worker's base to its proposal. If the project
    /// file differs from both, the diff from the same base to it follows. `offset` is a
    /// byte of the whole text and stays valid while `revision` is the same.
    pub fn review_page(&self, workspace: &Workspace, path: &str, offset: usize) -> Result<Value> {
        let saved = self
            .0
            .iter()
            .find(|entry| entry.path == path)
            .ok_or("not a worker change")?;
        let key = SnapshotPath::new(path)?;
        workspace.check_snapshot_source(&key)?;
        let current =
            SnapshotPlan::capture(&WorkspaceRoot::new(workspace.root())?, [key], usize::MAX)?;
        let current = match &current.entries()[0].change {
            SnapshotChange::Delete => None,
            SnapshotChange::Contents(bytes) => Some(bytes.as_slice()),
        };
        let versions = [saved.before.as_deref(), current, saved.after.as_deref()];
        let revision = revision(path, versions);
        let [base, current, proposed] =
            versions.map(|bytes| bytes.map(std::str::from_utf8).transpose());
        let (base, current, proposed) = (base?, current?, proposed?);
        let project_file = if current == base {
            "same_as_base"
        } else if current == proposed {
            "same_as_proposal"
        } else {
            "changed"
        };
        let mut diff = String::new();
        append_diff(&mut diff, path, ("base", base), ("proposed", proposed));
        if project_file == "changed" {
            append_diff(&mut diff, path, ("base", base), ("project", current));
        }
        let (text, next) = page(&diff, offset);
        let mut data =
            json!({"path":path,"revision":revision,"project_file":project_file,"diff":text});
        if let Some(next) = next {
            data["next_offset"] = json!(next);
        }
        Ok(data)
    }
}

pub(super) fn resolve(
    base: &SnapshotEntry,
    proposed: &SnapshotEntry,
    current: &SnapshotEntry,
    resolution: Resolution,
) -> Result<PendingModification> {
    let [
        SnapshotChange::Contents(base),
        SnapshotChange::Contents(now),
        SnapshotChange::Contents(worker),
    ] = [&base.change, &current.change, &proposed.change]
    else {
        return Err("only existing text files can be merged".into());
    };
    if resolution.revision != revision(&resolution.path, [Some(base), Some(now), Some(worker)]) {
        return Err("stale conflict; inspect agent_diff again".into());
    }
    let merged = resolution.merged.into_bytes();
    if [&merged, base, now, worker].iter().any(|v| v.contains(&0))
        || merged == *base
        || merged == *now
        || merged == *worker
        || merged.is_empty()
    {
        return Err("expected a merged text preserving both edits".into());
    }
    if merge_text(MergeSnapshots {
        base: std::str::from_utf8(base)?,
        current: std::str::from_utf8(now)?,
        proposed: std::str::from_utf8(worker)?,
    })
    .is_ok()
    {
        return Err("manual resolution requires a genuine text conflict".into());
    }
    Ok(PendingModification {
        path: current.path.clone(),
        before: Some(now.clone()),
        after: Some(merged),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn diff_marks_absent_versions_and_missing_final_newlines() {
        let mut created = String::new();
        append_diff(
            &mut created,
            "a.rs",
            ("base", None),
            ("proposed", Some("x\n")),
        );
        assert_eq!(
            created,
            "--- /dev/null\n+++ proposed/a.rs\n@@ -0,0 +1 @@\n+x\n"
        );
        let mut edited = String::new();
        let old = "1\n2\n3\n4\n5\nold";
        let new = "1\n2\n3\n4\n5\nnew\n";
        append_diff(
            &mut edited,
            "a.rs",
            ("base", Some(old)),
            ("proposed", Some(new)),
        );
        assert!(
            !edited.contains(" 1\n") && !edited.contains(" 2\n"),
            "{edited}"
        );
        assert!(
            edited.contains("-old\n\\ No newline at end of file\n+new\n"),
            "{edited}"
        );
    }

    #[test]
    fn pages_break_at_lines_and_join_into_the_whole_text() {
        for text in [
            "строка диффа\n".repeat(3000),
            "🦊".repeat(PAGE_BYTES),
            String::new(),
        ] {
            let (mut joined, mut offset) = (String::new(), Some(0));
            while let Some(at) = offset {
                let (part, next) = page(&text, at);
                assert!(part.len() <= PAGE_BYTES);
                assert!(next.is_none_or(|next| next > at));
                assert!(next.is_none() || !text.contains('\n') || part.ends_with('\n'));
                joined.push_str(part);
                offset = next;
            }
            assert_eq!(joined, text);
        }
        assert_eq!(page("abc", 10), ("", None));
    }
}
