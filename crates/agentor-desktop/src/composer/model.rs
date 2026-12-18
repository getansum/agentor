//! Presentation labels only; attachment ownership stays with the draft.
use crate::contracts::Attachment;
pub use agentor_desktop_model::composer::{Event, Props};
pub(super) use agentor_desktop_model::composer::{Picker, ViewModel};

pub(super) fn attachment_label(file: &Attachment) -> String {
    match file {
        Attachment::File(path) => path
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned(),
        Attachment::Clipboard(_) => "Clipboard image".to_owned(),
    }
}
