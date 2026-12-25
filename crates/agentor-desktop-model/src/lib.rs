//! Presentation contracts and transitions. Independent of GPUI, Tokio and runtime.
pub mod activity;
pub mod agents;
pub mod composer;
pub mod context;
pub mod contracts;
pub mod conversation;
pub mod default_model;
mod delivery;
pub mod fixtures;
pub mod next_model;
pub mod notifications;
pub mod permissions;
pub mod questions;
pub mod sessions;
pub mod setup;
pub mod tasks;
pub mod tool_detail;
pub use delivery::{Delivery, Origin};
