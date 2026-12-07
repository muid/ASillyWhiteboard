//! A Silly Whiteboard's interface: a toolbar and a canvas of strokes — shared by the
//! desktop and web builds.
//!
//! The UI is thin: it draws and sends
//! [`Command`](aswb_core::protocol::Command)s to a
//! [`Backend`](aswb_core::protocol::Backend). The shell supplies a [`Host`]
//! for the things only it can do (notifications, quitting).

#![deny(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::unimplemented,
    clippy::todo,
    clippy::unreachable
)]

/// Look up an English UI string in the current language (see [`i18n`]).
#[macro_export]
macro_rules! tl {
    ($s:literal) => {
        $crate::i18n::t($s)
    };
}

mod app;
pub mod i18n;
pub mod settings;
pub mod theme;
mod widgets;

pub use app::{BoardUi, Host, TitleBar};
pub use settings::Settings;
