//! Process-local diagnostic recorder. Metadata and optional, private content travel
//! separately. The product journal is never needed to construct a report.
mod capture;
mod layer;
pub mod preference;
mod recording;
mod store;
#[cfg(test)]
mod test_support;

pub use capture::{ArtifactKind, capture, capture_json};
use recording::Record;
pub use recording::{Guard, Mode, directory, start};
use store::AppendError;
pub use store::{clear, inspection, report};
#[doc(hidden)]
pub use tracing::{self, Event, Metadata, Subscriber, span, subscriber};
pub use tracing::{Instrument, Level, Span, enabled, field, info_span};

// The name is a mandatory literal, never derived from user data. The layer
// accepts only events emitted here, not arbitrary dependency logging.
#[macro_export]
macro_rules! record {
    ($level:expr, event = $name:literal $(, $($fields:tt)*)?) => {
        $crate::tracing::event!(name: $name, target: "agentor_diagnostics", $level, event = $name $(, $($fields)*)?)
    };
}
#[macro_export]
macro_rules! info { ($($args:tt)*) => { $crate::record!($crate::Level::INFO, $($args)*) }; }
#[macro_export]
macro_rules! warn { ($($args:tt)*) => { $crate::record!($crate::Level::WARN, $($args)*) }; }
#[macro_export]
macro_rules! error { ($($args:tt)*) => { $crate::record!($crate::Level::ERROR, $($args)*) }; }
#[macro_export]
macro_rules! debug { ($($args:tt)*) => { $crate::record!($crate::Level::DEBUG, $($args)*) }; }
