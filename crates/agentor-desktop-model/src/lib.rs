//! Presentation contracts and transitions. Independent of GPUI, Tokio and runtime.
pub mod activity;
pub mod agents;
pub mod composer;
pub mod context;
pub mod contracts;
pub mod conversation;
mod delivery;
pub mod diagnostics;
pub mod notifications;
pub mod permissions;
pub mod questions;
pub mod sessions;
pub mod settings;
pub mod tasks;
pub mod tool_detail;
pub use delivery::{Delivery, Origin};
