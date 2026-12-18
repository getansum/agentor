//! Map transcript roles to GPUI labels and glyphs without coupling the projection to GPUI.
pub(super) use agentor_desktop_model::conversation::{Role, Row, ViewModel};
use gpui_component::IconName;

pub(super) fn author(role: &Role) -> (&'static str, IconName) {
    match role {
        Role::User => ("You", IconName::User),
        Role::Agent => ("Agentor", IconName::Bot),
        Role::Question => ("Question", IconName::Bot),
    }
}
