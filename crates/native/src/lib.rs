//! A Silly Whiteboard's desktop backend.
//!
//! [`NativeBackend`] runs its work on a worker thread and reports back through
//! [`Event`](aswb_core::protocol::Event)s, so the UI never waits on it.

#![deny(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::unimplemented,
    clippy::todo,
    clippy::unreachable
)]

pub mod backend;
pub mod paths;

pub use backend::NativeBackend;

/// Unix seconds now.
pub fn now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX))
}
