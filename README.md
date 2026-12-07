# A Silly Whiteboard

A Rust workspace 
- pure logic in `core`
- a worker-thread backend in `native`
- a shared egui UI in `ui-egui`
- thin shells in `apps`
- and `cargo xtask ci` as the gate.

Boards persist as SQLite `.aswb` files.
Two instances sharing one file notice each other's writes — a change counter
is polled, the board reloads when it moves, and pending local edits autosave
while the file is quiet.

## Workspace map

```text
crates/
  core        aswb-core       pure and wasm-safe: the board, its strokes and
                               the Command/Event protocol the UI and backend speak
  native      aswb-native     desktop only: NativeBackend runs its work on a
                               worker thread; data/log paths per OS
  ui-egui     aswb-ui-egui    the shared egui UI (desktop and web): BoardUi,
                               the Host trait, theme::Tokens, widgets, tl!
apps/
  aswb                        desktop shell (eframe): window, logging,
                               settings file, repaint waker
  aswb-web                    the same UI in the browser (trunk), with an
                               inline backend instead of a worker thread
xtask/                        cargo xtask ci — fmt, clippy, test
```

Layering: `core` depends on no other workspace crate and must build for
`wasm32-unknown-unknown`. `native` may use `core`. `ui-egui` may use `core`.
Nothing below the apps opens windows.

The protocol: the UI sends `Command`s (`Load`, `Save`, `ListBoards`, …) and
drains `Event`s (`Loaded`, `Saved`, `Failed`, …) once per frame — so the
desktop backend does its work on a thread and the web backend answers inline,
and neither ever blocks a frame. The shell supplies a `Host` for the things
only it can do (notifications, file dialogs, quitting).

## Run it

```sh
cargo run -p aswb                 # the desktop window
cargo xtask ci                    # fmt --check, clippy -D warnings, test
cd apps/aswb-web && trunk serve   # the web build (needs trunk + wasm target)
```

## The rules this mirrors

Every crate root carries
`#![deny(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::unimplemented, clippy::todo, clippy::unreachable)]`
and the workspace forbids `unsafe_code`: a bad settings file or a dead worker
thread produces a logged error, never a panic. UI strings go through `tl!`,
colours through `theme::Tokens`, controls through `widgets.rs`.
