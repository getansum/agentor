//! Shared GPUI controls. This crate knows nothing about sessions or the runtime.
mod controls;
pub mod theme;

pub use controls::{control, icon, send};
