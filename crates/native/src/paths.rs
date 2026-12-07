//! Where the app keeps its files: a data folder per OS convention, and a logs
//! folder inside it.

use std::path::{Path, PathBuf};

/// The app's folders under the user's data directory.
pub struct Paths {
    root: PathBuf,
}

impl Paths {
    /// The data folder for `app_dir` (for example `"ASillyWhiteboard"`). The
    /// folder itself isn't created until something writes under it.
    ///
    /// `legacy` is the name a previous version used: its folder is renamed
    /// across on first run so existing boards and settings follow the rename.
    pub fn new(app_dir: &str, legacy: Option<&str>) -> Result<Self, String> {
        let base = base_data_dir().ok_or_else(|| "no data folder on this system".to_owned())?;
        let root = base.join(app_dir);
        if !root.exists() {
            if let Some(old) = legacy.map(|l| base.join(l)).filter(|p| p.exists()) {
                if let Err(e) = std::fs::rename(&old, &root) {
                    log::warn!(
                        "couldn't migrate the data folder {} → {}: {e}",
                        old.display(),
                        root.display()
                    );
                }
            }
        }
        Ok(Self { root })
    }

    /// The data folder itself.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// The logs folder inside the data folder.
    pub fn logs(&self) -> PathBuf {
        self.root.join("logs")
    }
}

/// The OS's per-user data directory.
fn base_data_dir() -> Option<PathBuf> {
    #[cfg(windows)]
    {
        std::env::var_os("LOCALAPPDATA").map(PathBuf::from)
    }
    #[cfg(target_os = "macos")]
    {
        std::env::var_os("HOME").map(|h| PathBuf::from(h).join("Library/Application Support"))
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        std::env::var_os("XDG_DATA_HOME")
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/share")))
    }
}
