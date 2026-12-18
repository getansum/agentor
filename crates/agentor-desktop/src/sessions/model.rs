//! Project display name for the sidebar, including filesystem roots.
pub(super) use agentor_desktop_model::sessions::{Edit, ViewModel};
pub use agentor_desktop_model::sessions::{Event, Props};

pub(super) fn project_name(path: &std::path::Path) -> String {
    path.file_name()
        .unwrap_or(path.as_os_str())
        .to_string_lossy()
        .into_owned()
}
