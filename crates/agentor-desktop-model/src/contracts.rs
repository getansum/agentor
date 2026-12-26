use std::{path::PathBuf, sync::Arc};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Attachment {
    File(PathBuf),
    WorkspaceFile(String),
    Clipboard(Arc<[u8]>),
}

/// A message the runtime accepted and then refused before sending anything.
/// Its draft was already cleared, so the editor takes it back once.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Unsent {
    /// Grows with every refusal in the window; tells a new one from a repeat.
    pub sequence: u64,
    pub session: i64,
    pub text: String,
    pub attachments: Vec<Attachment>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    pub number: i64,
    pub title: String,
    pub busy: bool,
    pub waiting: bool,
}
