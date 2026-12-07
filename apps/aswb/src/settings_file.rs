//! The settings file: JSON in the app's data folder. A missing or corrupt file
//! means defaults, never a crash.

use std::path::{Path, PathBuf};

use aswb_ui_egui::Settings;

const FILE_NAME: &str = "aswb.settings.json";
/// The pre-rename settings file — kept in use when it's what the
/// (migrated) data folder already holds.
const LEGACY_FILE_NAME: &str = "whiteboard.settings.json";

/// Where settings live, or `None` where the system has no data folder.
pub fn path() -> Option<PathBuf> {
    let p = aswb_native::paths::Paths::new("ASillyWhiteboard", Some("Whiteboard")).ok()?;
    let new = p.root().join(FILE_NAME);
    let legacy = p.root().join(LEGACY_FILE_NAME);
    Some(if !new.exists() && legacy.exists() {
        legacy
    } else {
        new
    })
}

/// Reads the settings file; anything unreadable or unparseable is defaults.
pub fn load(path: &Path) -> Settings {
    match std::fs::read_to_string(path) {
        Ok(text) => serde_json::from_str(&text).unwrap_or_else(|e| {
            log::warn!("bad settings file {}: {e}", path.display());
            Settings::default()
        }),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Settings::default(),
        Err(e) => {
            log::warn!("couldn't read {}: {e}", path.display());
            Settings::default()
        }
    }
}

/// Writes the settings file, creating the data folder first.
pub fn save(path: &Path, settings: &Settings) {
    if let Some(dir) = path.parent() {
        if let Err(e) = std::fs::create_dir_all(dir) {
            log::warn!("couldn't create {}: {e}", dir.display());
            return;
        }
    }
    match serde_json::to_string_pretty(settings) {
        Ok(text) => {
            if let Err(e) = std::fs::write(path, text) {
                log::warn!("couldn't save {}: {e}", path.display());
            }
        }
        Err(e) => log::warn!("couldn't encode settings: {e}"),
    }
}
