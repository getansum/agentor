//! Metadata projections and transient previews requested by the inspector.
pub mod browser;
pub mod comparison;
use serde_json::Value;
use std::collections::{HashMap, HashSet};

#[derive(Clone, Debug)]
pub struct Event {
    pub seq: i64,
    pub operation: i64,
    pub parent: i64,
    pub elapsed_us: u64,
    pub name: String,
    pub fields: Value,
    pub has_content: bool,
}

impl Event {
    pub fn snapshot_kind(&self) -> Option<&str> {
        let kind = self.fields["kind"].as_str()?;
        (self.has_content && self.name == "artifact" && matches!(kind, "Context" | "ModelRequest"))
            .then_some(kind)
    }

    pub fn issue(&self) -> bool {
        matches!(self.fields["level"].as_str(), Some("WARN" | "ERROR"))
            || self.name == "panic"
            || ["dropped", "write_failures"]
                .iter()
                .any(|k| self.fields[*k].as_u64().is_some_and(|v| v > 0))
            || self.name.ends_with("_failed")
            || self.name.ends_with("_cancelled")
    }

    pub fn label(&self) -> String {
        if self.name == "operation_started"
            && let Some(kind) = self.fields["kind"].as_str()
        {
            return match self.fields["tool"].as_str() {
                Some(tool) => format!("{kind} · {tool}"),
                None => kind.to_owned(),
            };
        }
        if self.has_content
            && let Some(kind) = self.fields["kind"].as_str()
        {
            return kind.to_owned();
        }
        self.name.clone()
    }

    /// Relative to run start, preserving sub-millisecond differences.
    pub fn timestamp(&self) -> String {
        format!(
            "+{}.{:06}s",
            self.elapsed_us / 1_000_000,
            self.elapsed_us % 1_000_000
        )
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum View {
    Timeline,
    Tree,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Row {
    /// Index in the original slice, independent of filtering or display order.
    pub index: usize,
    pub depth: usize,
    pub expandable: bool,
}

/// Input is in recording order. Tree filtering retains the path to each issue;
/// timeline filtering ignores collapsed operations and shows only matching events.
pub fn rows(events: &[Event], view: View, collapsed: &HashSet<i64>, issues_only: bool) -> Vec<Row> {
    let matches = |event: &Event| !issues_only || event.issue();
    if view == View::Timeline {
        return events
            .iter()
            .enumerate()
            .filter(|(_, event)| matches(event))
            .map(|(index, _)| Row {
                index,
                depth: 0,
                expandable: false,
            })
            .collect();
    }

    // Only link to earlier starts. Missing starts produce roots, and even malformed
    // parent IDs cannot introduce cycles. Interleaved operations need no close event.
    let mut starts = HashMap::new();
    let mut parents = Vec::with_capacity(events.len());
    for (index, event) in events.iter().enumerate() {
        let start = event.name == "operation_started";
        let owner = if start { event.parent } else { event.operation };
        parents.push(starts.get(&owner).copied());
        if start && event.operation > 0 {
            starts.entry(event.operation).or_insert(index);
        }
    }

    // Build sibling stacks backwards so visible descendants are known before
    // deciding whether to keep their parent. Use a virtual root at events.len().
    let root = events.len();
    let mut children = vec![Vec::new(); root + 1];
    for (index, event) in events.iter().enumerate().rev() {
        if matches(event) || !children[index].is_empty() {
            children[parents[index].unwrap_or(root)].push(index);
        }
    }
    let mut result = Vec::new();
    let mut stack: Vec<_> = children[root].iter().map(|&index| (index, 0)).collect();
    while let Some((index, depth)) = stack.pop() {
        let expandable = !children[index].is_empty();
        result.push(Row {
            index,
            depth,
            expandable,
        });
        if expandable && !collapsed.contains(&events[index].operation) {
            stack.extend(children[index].iter().map(|&child| (child, depth + 1)));
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn event(operation: i64, parent: i64, name: &str) -> Event {
        Event {
            seq: 42,
            operation,
            parent,
            elapsed_us: 1_000_023,
            name: name.into(),
            fields: Value::Null,
            has_content: false,
        }
    }

    #[test]
    fn interleaved_operations_keep_original_indices_and_issue_paths() {
        let events = [
            event(1, 0, "operation_started"),
            event(2, 1, "operation_started"),
            event(3, 1, "operation_started"),
            event(2, 1, "tool_failed"),
            event(1, 0, "operation_closed"),
        ];
        let tree = rows(&events, View::Tree, &HashSet::new(), false);
        assert_eq!(
            tree.iter().map(|r| (r.index, r.depth)).collect::<Vec<_>>(),
            [(0, 0), (1, 1), (3, 2), (2, 1), (4, 1)]
        );
        let collapsed = HashSet::from([2]);
        assert_eq!(rows(&events, View::Tree, &collapsed, true), &tree[..2]);
        assert!(tree[1].expandable);
        assert!(!tree[3].expandable);
        assert_eq!(
            rows(&events, View::Timeline, &collapsed, true),
            [Row {
                index: 3,
                depth: 0,
                expandable: false
            }]
        );
    }

    #[test]
    fn missing_starts_and_unscoped_events_remain_visible() {
        let events = [
            event(7, 7, "operation_started"),
            event(6, 0, "operation_closed"),
            event(0, 0, "run_failed"),
        ];
        assert_eq!(
            rows(&events, View::Tree, &HashSet::new(), false),
            rows(&events, View::Timeline, &HashSet::new(), false)
        );
        assert!(!events[1].issue());
    }

    #[test]
    fn summaries_use_recorded_metadata() {
        let mut start = event(2, 1, "operation_started");
        start.fields = json!({"kind":"tool", "tool":"read"});
        assert_eq!(start.label(), "tool · read");
        assert_eq!(start.timestamp(), "+1.000023s");
        let mut warning = event(2, 1, "context_retry");
        warning.fields = json!({"level":"WARN"});
        assert!(warning.issue());
    }
}
