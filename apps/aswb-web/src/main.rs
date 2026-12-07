//! A Silly Whiteboard in the browser: the same UI as the desktop build, run by trunk.

#![deny(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::unimplemented,
    clippy::todo,
    clippy::unreachable
)]

#[cfg(target_arch = "wasm32")]
mod web;

#[cfg(target_arch = "wasm32")]
fn main() {
    web::start();
}

// A native build of this crate is an empty shell; the workspace still checks
// it, and it keeps `cargo check --workspace` honest on any OS.
#[cfg(not(target_arch = "wasm32"))]
fn main() {}
