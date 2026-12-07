//! A Silly Whiteboard: a drawing window in the launcher's shape.
//!
//! The shell owns the things only a desktop process can do — logging, the
//! settings file, waking the UI when the backend thread answers — and hands
//! the window's contents to the shared [`BoardUi`].

#![cfg_attr(windows, windows_subsystem = "windows")]
#![deny(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::unimplemented,
    clippy::todo,
    clippy::unreachable
)]

mod logging;
mod settings_file;

use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::{Arc, Mutex, PoisonError};

use aswb_core::protocol::{Backend, Command};
use aswb_native::NativeBackend;
use aswb_ui_egui::{BoardUi, Host};

fn main() -> ExitCode {
    // First, so every start-up warning is recorded.
    logging::install();
    // `std::env::args` panics on an argument that is not UTF-8; an argument we
    // cannot read is one we would have ignored anyway.
    let args: Vec<String> = std::env::args_os()
        .skip(1)
        .filter_map(|a| match a.into_string() {
            Ok(a) => Some(a),
            Err(bad) => {
                log::warn!(
                    "ignoring an argument that is not valid UTF-8: {}",
                    bad.to_string_lossy()
                );
                None
            }
        })
        .collect();
    if args.iter().any(|a| a == "--version" || a == "-V") {
        println!("aswb {}", env!("CARGO_PKG_VERSION"));
        return ExitCode::SUCCESS;
    }

    let waker = Arc::new(Waker::default());
    let backend_waker = {
        let waker = waker.clone();
        move || waker.wake()
    };
    let mut backend = NativeBackend::new(backend_waker);
    // A positional argument is a board file to open — the same path the
    // Open dialog takes (multi-board files get the picker).
    if let Some(path) = args.iter().find(|a| !a.starts_with('-')) {
        backend.send(Command::ListBoards {
            path: Some(PathBuf::from(path)),
            must_pick: true,
        });
    }

    let settings_path = settings_file::path();
    let settings = settings_path
        .as_deref()
        .map(settings_file::load)
        .unwrap_or_default();

    let result = eframe::run_native(
        "A Silly Whiteboard",
        native_options(settings_path),
        Box::new(move |cc| {
            waker.set_window(cc.egui_ctx.clone());
            Ok(Box::new(Shell {
                ui: BoardUi::new(&cc.egui_ctx, Box::new(backend), settings),
            }))
        }),
    );
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            log::error!("{e}");
            ExitCode::FAILURE
        }
    }
}

/// The native window and renderer setup.
fn native_options(persistence_path: Option<PathBuf>) -> eframe::NativeOptions {
    let viewport = egui::ViewportBuilder::default()
        .with_title("A Silly Whiteboard")
        .with_inner_size([960.0, 640.0])
        .with_min_inner_size([640.0, 420.0]);
    eframe::NativeOptions {
        viewport,
        persist_window: true,
        persistence_path,
        ..Default::default()
    }
}

/// How the backend thread reaches the window: once `open` has stored the
/// context, `wake` asks egui for a repaint so a worker's answer is drawn the
/// moment it lands rather than on the next mouse move.
#[derive(Default)]
struct Waker {
    window: Mutex<Option<egui::Context>>,
}

impl Waker {
    fn set_window(&self, ctx: egui::Context) {
        *self.window.lock().unwrap_or_else(PoisonError::into_inner) = Some(ctx);
    }

    fn wake(&self) {
        if let Some(ctx) = self
            .window
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_ref()
        {
            ctx.request_repaint();
        }
    }
}

/// The eframe app: owns the shared UI and gives it the shell's [`Host`].
struct Shell {
    ui: BoardUi,
}

impl eframe::App for Shell {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        let mut host = DesktopHost { ctx: ctx.clone() };
        self.ui.ui(ctx, &mut host);
    }

    fn save(&mut self, _storage: &mut dyn eframe::Storage) {
        if let Some(path) = settings_file::path() {
            settings_file::save(&path, &self.ui.settings);
        }
    }
}

/// The shell's half of the UI contract: what only a desktop process can do.
struct DesktopHost {
    ctx: egui::Context,
}

impl Host for DesktopHost {
    fn notify(&mut self, title: &str, body: &str) {
        // A real shell would post a system notification here.
        log::info!("notification: {title}: {body}");
    }

    fn quit(&mut self) {
        self.ctx.send_viewport_cmd(egui::ViewportCommand::Close);
    }

    fn can_pick_files(&self) -> bool {
        true
    }

    fn pick_save_path(&mut self, suggested: &str) -> Option<PathBuf> {
        rfd::FileDialog::new()
            .add_filter("A Silly Whiteboard", &["aswb"])
            .set_file_name(suggested)
            .save_file()
    }

    fn pick_open_path(&mut self) -> Option<PathBuf> {
        rfd::FileDialog::new()
            // `awb` is the pre-rename extension — old files still open.
            .add_filter("A Silly Whiteboard", &["aswb", "awb"])
            .pick_file()
    }

    fn now_iso(&self) -> String {
        // Local time with offset — whole seconds keep files tidy.
        jiff::Zoned::now()
            .strftime("%Y-%m-%dT%H:%M:%S%:z")
            .to_string()
    }

    fn clipboard_image(&self) -> Option<(usize, usize, Vec<u8>)> {
        let img = arboard::Clipboard::new().ok()?.get_image().ok()?;
        Some((img.width, img.height, img.bytes.into_owned()))
    }
}
