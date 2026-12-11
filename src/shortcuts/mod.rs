//! What the GlobalShortcuts portal is made of, apart from the D-Bus interface itself.
//!
//! niri has no protocol for an application to grab keys, only its config. So the portal owns
//! a file of binds ([`file`]) that the user's niri config includes; every bind runs this
//! binary with `--activate APP SHORTCUT`, which tells the running portal over a private
//! D-Bus interface ([`activation`]), and the portal emits `Activated`.
//!
//! * [`trigger`]: the XDG spec's and niri's notations for a key combination.
//! * [`kdl`]: the bind file's syntax, and finding the include line in niri's config.
//! * [`niri`]: keeping the file in step with the live sessions and rolling back what niri
//!   refuses.
//! * [`store`]: the keys the user chose, remembered per application.

pub mod activation;
pub mod kdl;
pub mod niri;
pub mod store;
pub mod trigger;

use std::path::{Path, PathBuf};

use trigger::Trigger;

/// One shortcut that niri has to know about.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Bind {
    pub app_id: String,
    pub shortcut_id: String,
    pub trigger: Trigger,
}

/// How a key press reaches the application.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    /// niri only fires binds on press: the portal sends `Deactivated` right after `Activated`.
    Tap,
    /// niri runs a second command on release, so `Deactivated` follows the real release.
    PressRelease,
}

pub fn config_home() -> PathBuf {
    std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| std::env::var_os("HOME").map(|h| Path::new(&h).join(".config")))
        .unwrap_or_else(|| PathBuf::from("/nonexistent"))
}

pub fn state_home() -> PathBuf {
    std::env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| std::env::var_os("HOME").map(|h| Path::new(&h).join(".local/state")))
        .unwrap_or_else(|| PathBuf::from("/nonexistent"))
}

/// The bind file niri includes.
pub fn file() -> PathBuf {
    config_home().join("xdg-desktop-portal-gpui/niri-shortcuts.kdl")
}

/// Replaces `path` with `contents` so a reader (niri watches the file) never sees half of it.
pub fn write_atomic(path: &Path, contents: &str) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let mut temporary = path.as_os_str().to_owned();
    temporary.push(format!(".{}.tmp", std::process::id()));
    let temporary = PathBuf::from(temporary);
    std::fs::write(&temporary, contents)?;
    std::fs::rename(&temporary, path).inspect_err(|_| {
        let _ = std::fs::remove_file(&temporary);
    })
}
