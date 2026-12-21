//! Sidebar selection follows the host snapshot, not the lifetime of a view.
use crate::contracts::Entry;
use std::path::PathBuf;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Group {
    pub directory: PathBuf,
    pub label: String,
    pub entries: Vec<Entry>,
}

#[derive(Clone, Default)]
pub struct Props {
    pub directory: PathBuf,
    pub groups: Vec<Group>,
    pub entries: Vec<Entry>,
    pub current: Option<i64>,
    /// A host command is in flight, possibly from a different component.
    pub pending: bool,
}

impl Props {
    pub fn awaiting_snapshot(&self) -> bool {
        self.current.is_none() && self.entries.is_empty()
    }

    /// Keep the saved catalogue visible until the active host supplies a snapshot.
    pub fn catalogue_entries<'a>(&'a self, group: &'a Group) -> &'a [Entry] {
        if group.directory == self.directory && !self.awaiting_snapshot() {
            &self.entries
        } else {
            &group.entries
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Event {
    Switch(i64),
    NewSession(PathBuf),
    OpenSaved(PathBuf, i64),
    Rename(PathBuf, i64, String),
    Delete(PathBuf, i64),
    PickFolder,
    RemoveFolder(PathBuf),
    /// Return from a subagent to the current conversation without switching sessions.
    ShowMain,
    /// Local change to the editor; no acknowledgement needed.
    Changed,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Edit {
    Rename(PathBuf, i64),
}

pub struct ViewModel {
    pub props: Props,
    pub edit: Option<Edit>,
}

impl ViewModel {
    pub fn new(props: Props) -> Self {
        Self { props, edit: None }
    }

    pub fn sync(&mut self, props: Props, ack: Option<bool>) {
        let changed = self.props.current != props.current;
        self.props = props;
        if changed
            || ack == Some(true)
            || self.edit.as_ref().is_some_and(|edit| !self.allowed(edit))
        {
            self.edit = None;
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

    fn rename_entry(&self, path: &std::path::Path, number: i64) -> Option<&Entry> {
        if path == self.props.directory && !self.props.awaiting_snapshot() {
            return self.entry(number);
        }
        let group = self.props.groups.iter().find(|g| g.directory == path)?;
        self.props
            .catalogue_entries(group)
            .iter()
            .find(|e| e.number == number)
    }

    fn allowed(&self, edit: &Edit) -> bool {
        match edit {
            Edit::Rename(path, number) => self.rename_entry(path, *number).is_some(),
        }
    }

    pub fn begin(&mut self, edit: Edit) -> Option<String> {
        if self.props.pending {
            return None;
        }
        let title = match &edit {
            Edit::Rename(path, number) => self.rename_entry(path, *number)?.title.clone(),
        };
        self.edit = Some(edit);
        Some(title)
    }

    pub fn confirm(&self, title: &str) -> Option<Event> {
        if self.props.pending {
            return None;
        }
        let title = title.trim();
        Some(match self.edit.as_ref()? {
            _ if title.is_empty() => return None,
            Edit::Rename(path, number) => Event::Rename(path.clone(), *number, title.into()),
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
        Some(Event::ShowMain)
    }
}
