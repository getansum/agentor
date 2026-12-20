//! Read requests are owned by one inspector. A newer selection invalidates every
//! outstanding reply, including a second request for the same artifact.
use super::{Event, Row, View, rows};
use std::collections::HashSet;

pub struct Run {
    pub id: i64,
    pub number: i64,
    pub events: usize,
    pub has_content: bool,
    pub closed: bool,
}
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Query {
    Runs,
    Events(i64),
    Content(i64, i64),
    Compare { run: i64, before: i64, after: i64 },
}
pub enum Reply {
    Runs(Vec<Run>),
    Events(Vec<Event>),
    Content(String),
}

/// Preserve the recorded text, including JSON key order and whitespace.
pub fn preview(data: Vec<u8>) -> String {
    let bytes = data.len();
    let Ok(text) = String::from_utf8(data) else {
        return format!("Binary data · {bytes} bytes");
    };
    if text.contains('\0') {
        return format!("Binary data · {bytes} bytes");
    }
    if text.is_empty() {
        return "Empty content".into();
    }
    text
}

const PAGE_BYTES: usize = 8192;

#[derive(Default)]
pub struct Browser {
    pub runs: Vec<Run>,
    pub run: Option<i64>,
    pub events: Vec<Event>,
    pub visible: Vec<Row>,
    pub issues_only: bool,
    pub tree: bool,
    pub collapsed: HashSet<i64>,
    pub selected: Option<usize>,
    baseline: Option<usize>,
    pub pending: Option<Query>,
    pub error: Option<&'static str>,
    content: Option<String>,
    offset: usize,
    generation: u64,
}
impl Browser {
    pub fn select(&mut self, index: Option<usize>) {
        self.generation += 1;
        self.pending = None;
        self.error = None;
        self.selected = index;
        self.content = None;
        self.offset = 0;
    }
    pub fn reveal(&self) -> Option<Query> {
        let event = self.events.get(self.selected?)?;
        event
            .has_content
            .then_some(Query::Content(self.run?, event.seq))
    }
    pub fn baseline(&self) -> Option<&Event> {
        self.events.get(self.baseline?)
    }
    pub fn toggle_baseline(&mut self) {
        self.baseline = if self.selected == self.baseline {
            None
        } else {
            self.selected
                .filter(|&i| self.events.get(i).and_then(Event::snapshot_kind).is_some())
        };
        self.select(self.selected);
    }
    pub fn comparison(&self) -> Option<Query> {
        let a = self.baseline()?;
        let b = self.events.get(self.selected?)?;
        if a.seq == b.seq || a.snapshot_kind()? != b.snapshot_kind()? {
            return None;
        }
        Some(Query::Compare {
            run: self.run?,
            before: a.seq,
            after: b.seq,
        })
    }
    pub fn begin(&mut self, q: Query) -> u64 {
        match q {
            Query::Runs => {
                self.runs.clear();
                self.reset(None);
            }
            Query::Events(id) => self.reset(Some(id)),
            Query::Content(..) | Query::Compare { .. } => self.select(self.selected),
        }
        self.pending = Some(q);
        self.generation
    }
    fn reset(&mut self, id: Option<i64>) {
        self.run = id;
        self.baseline = None;
        self.events.clear();
        self.collapsed.clear();
        self.visible.clear();
        self.issues_only = false;
        self.select(None);
    }
    pub fn finish(&mut self, ticket: u64, result: Option<Reply>) -> bool {
        if self.generation != ticket {
            return false;
        }
        let Some(q) = self.pending.take() else {
            return false;
        };
        match (q, result) {
            (Query::Runs, Some(Reply::Runs(runs))) => self.runs = runs,
            (Query::Events(_), Some(Reply::Events(events))) => {
                self.events = events;
                self.rebuild();
            }
            (Query::Content(..), Some(Reply::Content(text))) if self.reveal() == Some(q) => {
                self.content = Some(text)
            }
            (Query::Compare { .. }, Some(Reply::Content(text))) if self.comparison() == Some(q) => {
                self.content = Some(text)
            }
            (Query::Compare { .. }, _) => {
                self.error =
                    Some("Comparison unavailable. Check both recordings and the local key.")
            }
            (Query::Content(..), _) => {
                self.error = Some("Content unavailable. Check the recording and local key.")
            }
            _ => self.error = Some("Could not read local diagnostics. Try refreshing."),
        }
        true
    }
    pub fn rebuild(&mut self) {
        self.select(None);
        self.visible = rows(
            &self.events,
            if self.tree {
                View::Tree
            } else {
                View::Timeline
            },
            &self.collapsed,
            self.issues_only,
        );
    }
    // Keep text layout bounded even for very large files and unbroken lines.
    pub fn page(&self) -> Option<(&str, bool, bool)> {
        let text = self.content.as_deref()?;
        let start = text.floor_char_boundary(self.offset);
        let end = text.floor_char_boundary(self.offset + PAGE_BYTES);
        Some((&text[start..end], start > 0, end < text.len()))
    }
    pub fn move_page(&mut self, forward: bool) {
        if let Some((_, prev, next)) = self.page() {
            if forward && next {
                self.offset += PAGE_BYTES;
            } else if !forward && prev {
                self.offset -= PAGE_BYTES;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn comparison_requires_two_matching_snapshots_and_expires_on_run_change() {
        let mut b = Browser::default();
        let t = b.begin(Query::Events(9));
        let events = ["Context", "ModelRequest", "Context", "FileRead"]
            .into_iter()
            .enumerate()
            .map(|(i, kind)| Event {
                seq: i as i64,
                operation: 1,
                parent: 0,
                elapsed_us: 0,
                name: "artifact".into(),
                fields: serde_json::json!({"kind":kind}),
                has_content: true,
            })
            .collect();
        b.finish(t, Some(Reply::Events(events)));
        b.select(Some(0));
        b.toggle_baseline();
        assert!(b.comparison().is_none() && b.pending.is_none() && b.page().is_none());
        for i in [1, 3] {
            b.select(Some(i));
            assert!(b.comparison().is_none());
        }
        b.select(Some(2));
        let q = Query::Compare {
            run: 9,
            before: 0,
            after: 2,
        };
        assert_eq!(b.comparison(), Some(q));
        let t = b.begin(q);
        b.begin(Query::Events(10));
        assert!(!b.finish(t, Some(Reply::Content("stale".into()))));
        assert!(b.baseline().is_none() && b.page().is_none());
    }
    #[test]
    fn pages_preserve_exact_content_in_both_directions() {
        let text = format!(
            "{{\"z\": 0, \"a\":\"{}💡{}\"}}",
            "a".repeat(PAGE_BYTES - 17),
            "я".repeat(PAGE_BYTES)
        );
        let mut b = Browser {
            content: Some(preview(text.clone().into_bytes())),
            ..Default::default()
        };
        let mut pages = Vec::new();
        while let Some((s, _, more)) = b.page() {
            pages.push(s.to_owned());
            if !more {
                break;
            }
            b.move_page(true);
        }
        assert_eq!(pages.concat(), text);
        for page in pages.iter().rev() {
            assert_eq!(b.page().map(|p| p.0), Some(page.as_str()));
            b.move_page(false);
        }
        assert_eq!(preview(vec![255]), "Binary data · 1 bytes");
    }
    #[test]
    fn selection_drops_content_and_invalidates_even_same_event() {
        let mut b = Browser::default();
        let t = b.begin(Query::Events(7));
        b.finish(
            t,
            Some(Reply::Events(vec![Event {
                seq: 14,
                operation: 1,
                parent: 0,
                elapsed_us: 0,
                name: "artifact".into(),
                fields: Default::default(),
                has_content: true,
            }])),
        );
        b.select(Some(0));
        assert_eq!(b.reveal(), Some(Query::Content(7, 14)));
        let stale = b.begin(Query::Content(7, 14));
        b.select(Some(0));
        let fresh = b.begin(Query::Content(7, 14));
        assert!(!b.finish(stale, Some(Reply::Content("old".into()))));
        assert!(b.page().is_none());
        b.finish(fresh, Some(Reply::Content("abc💡".repeat(5000))));
        let first = b.page().map(|p| p.0.to_owned());
        b.move_page(true);
        b.move_page(false);
        assert_eq!(first.as_deref(), b.page().map(|p| p.0));
        b.begin(Query::Events(8));
        assert!(b.page().is_none() && b.reveal().is_none());
    }
}
