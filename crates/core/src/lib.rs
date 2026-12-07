//! A Silly Whiteboard core: everything that is pure data and logic.
//!
//! No I/O lives here, so the desktop shell, the web build and the tests share
//! it unchanged: the board and its strokes, and the protocol the UI and the
//! backend talk over. This crate must also build for `wasm32-unknown-unknown`.

#![deny(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::unimplemented,
    clippy::todo,
    clippy::unreachable
)]

pub mod board;
pub mod protocol;

pub use board::{Board, Link, Point, Stroke, StrokeKind, new_id};
