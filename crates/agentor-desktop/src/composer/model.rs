//! Presentation labels only; attachment ownership stays with the draft.
use crate::contracts::Attachment;
pub use agentor_desktop_model::composer::{Event, Props};
pub(super) use agentor_desktop_model::composer::{Mode, ViewModel};

pub(super) fn attachment_label(file: &Attachment) -> String {
    match file {
        Attachment::File(path) => path.to_string_lossy().into_owned(),
        Attachment::WorkspaceFile(path) => path.clone(),
        Attachment::Clipboard(_) => "Clipboard image".to_owned(),
    }
}
