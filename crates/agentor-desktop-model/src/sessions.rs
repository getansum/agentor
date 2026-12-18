//! Session navigation state. The host supplies snapshots and acknowledges requests;
//! streaming snapshots alone never commit an in-flight close.
use crate::contracts::Entry;
use std::path::PathBuf;

#[derive(Clone, Default)]
pub struct Props {
    pub directory: PathBuf,
    pub recent: Vec<PathBuf>,
    pub entries: Vec<Entry>,
    pub current: Option<i64>,
    /// Initial layout only. After construction Sessions owns the open tabs.
    pub tabs: Vec<i64>,
    /// A host command is in flight, possibly from a different component.
    pub pending: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Event {
    Switch(i64),
    /// Trimmed title and whether to fork the current session.
    Create(String, bool),
    Rename(String),
    Delete(i64),
    Refresh,
    Toggle,
    OpenProject(PathBuf),
    /// Local change to the editor or tab strip; no acknowledgement needed.
    Changed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Edit {
    Create,
    Fork,
    Rename,
    Delete(i64),
}

pub struct ViewModel {
    pub props: Props,
    pub edit: Option<Edit>,
    closing: Option<i64>,
}

impl ViewModel {
    pub fn new(props: Props) -> Self {
        let mut vm = Self {
            props,
            edit: None,
            closing: None,
        };
        vm.reconcile(true);
        vm
    }

    pub fn sync(&mut self, mut props: Props, ack: Option<bool>) {
        let changed = self.props.current != props.current;
        props.tabs = std::mem::take(&mut self.props.tabs);
        self.props = props;
        if let Some(success) = ack {
            let closing = self.closing.take();
            if success {
                if let Some(n) = closing
                    && self.props.current.is_some()
                    && self.props.current != Some(n)
                {
                    self.props.tabs.retain(|&m| m != n);
                }
                self.edit = None;
            }
        }
        if changed || self.edit.is_some_and(|edit| !self.allowed(edit)) {
            self.edit = None;
        }
        self.reconcile(changed);
    }

    fn reconcile(&mut self, open_current: bool) {
        // Preserve the restored tab order while waiting for the initial snapshot.
        let Some(current) = self.props.current else {
            return;
        };
        self.props
            .tabs
            .retain(|n| self.props.entries.iter().any(|e| e.number == *n));
        if open_current && !self.props.tabs.contains(&current) {
            self.props.tabs.push(current);
        }
    }

    pub fn entry(&self, n: i64) -> Option<&Entry> {
        self.props.entries.iter().find(|e| e.number == n)
    }

    pub fn title(&self) -> String {
        self.props
            .current
            .and_then(|n| self.entry(n))
            .map(|e| e.title.clone())
            .unwrap_or_default()
    }

    fn allowed(&self, edit: Edit) -> bool {
        match edit {
            Edit::Delete(n) => {
                self.props.current != Some(n) && self.entry(n).is_some_and(|e| !e.busy)
            }
            Edit::Rename | Edit::Fork => self.props.current.is_some(),
            Edit::Create => true,
        }
    }

    pub fn begin(&mut self, edit: Edit) -> Option<String> {
        if self.props.pending || !self.allowed(edit) {
            return None;
        }
        self.edit = Some(edit);
        Some(match edit {
            Edit::Rename => self.title(),
            Edit::Fork => format!("{} (fork)", self.title()),
            _ => String::new(),
        })
    }

    pub fn confirm(&self, title: &str) -> Option<Event> {
        if self.props.pending {
            return None;
        }
        let title = title.trim();
        Some(match self.edit? {
            Edit::Delete(n) => Event::Delete(n),
            _ if title.is_empty() => return None,
            Edit::Rename => Event::Rename(title.into()),
            Edit::Create => Event::Create(title.into(), false),
            Edit::Fork => Event::Create(title.into(), true),
        })
    }

    pub fn select(&mut self, n: i64) -> Option<Event> {
        if self.props.pending || self.entry(n).is_none() {
            return None;
        }
        self.edit = None;
        if self.props.current != Some(n) {
            return Some(Event::Switch(n));
        }
        if !self.props.tabs.contains(&n) {
            self.props.tabs.push(n);
        }
        Some(Event::Changed)
    }

    pub fn close(&mut self, n: i64) -> Option<Event> {
        if self.props.pending || !self.props.tabs.contains(&n) {
            return None;
        }
        if self.props.current == Some(n)
            && let Some(next) = self.props.tabs.iter().copied().find(|&m| m != n)
        {
            self.closing = Some(n);
            return self.select(next);
        }
        self.props.tabs.retain(|&m| m != n);
        Some(Event::Changed)
    }
}
