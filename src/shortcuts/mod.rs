//! What the GlobalShortcuts portal is made of, apart from the D-Bus interface itself.
//!
//! No Wayland protocol lets an application grab keys, so the portal has the compositor do it:
//! it puts a bind on each shortcut's key that runs this binary with
//! `--activate APP SHORTCUT` (and `--deactivate` on the release, where the compositor can
//! tell), which calls a private D-Bus interface of the running portal ([`activation`]), and
//! the portal emits `Activated`. How the binds get into the compositor depends on it, so
//! [`backend::Backend`] picks one at start-up:
//!
//! * niri has only its config: the portal owns a file of binds ([`file`]) that the user's
//!   config includes ([`niri`], [`kdl`]).
//! * sway takes `bindsym` at run time over its IPC ([`sway`], [`sway_config`]).
//! * Hyprland takes binds at run time over its socket: Lua `eval` (`hl.bind`) from Hyprland
//!   0.55 on, `keyword bind` before ([`hyprland`]).
//! * Any other compositor has no way to grab keys the portal could use, so it has no
//!   backend: `CreateSession` answers with a failure and applications fall back to their
//!   own key handling.
//!
//! Binds made at run time are lost when the compositor reloads, and [`runtime`] makes them
//! again. Ids that applications choose reach the compositors' command parsers, which is why
//! [`args`] encodes them.
//!
//! * [`trigger`]: the XDG spec's notation for a key combination, and each compositor's.
//! * [`store`]: the keys the user chose, remembered per application.

pub mod activation;
pub mod args;
pub mod backend;
pub mod hyprland;
pub mod kdl;
pub mod niri;
pub mod runtime;
pub mod store;
pub mod sway;
pub mod sway_config;
pub mod trigger;

use std::path::{Path, PathBuf};

use trigger::Trigger;

/// One shortcut that the compositor has to know about.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Bind {
    pub app_id: String,
    pub shortcut_id: String,
    pub trigger: Trigger,
}

/// How a key press reaches the application.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    /// The compositor only fires binds on press (older niri): the portal sends `Deactivated`
    /// right after `Activated`.
    Tap,
    /// The compositor runs a second command on release (sway, Hyprland, newer niri), so
    /// `Deactivated` follows the real release.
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

/// This binary's path, which the binds run. `current_exe` appends " (deleted)" after a
/// package update replaced the file; the new one is at the same path.
pub fn executable() -> PathBuf {
    let exe = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("xdg-desktop-portal-gpui"));
    match exe.to_str().and_then(|p| p.strip_suffix(" (deleted)")) {
        Some(path) => PathBuf::from(path),
        None => exe,
    }
}

/// Splits `binds` into one bind per key. Two shortcuts of one application with the same id
/// are the same bind (two sessions of one app); a different shortcut on a key that is
/// taken loses it, and comes back as the second list.
pub fn dedupe(binds: Vec<Bind>) -> (Vec<Bind>, Vec<Bind>) {
    let mut kept: Vec<Bind> = Vec::new();
    let mut lost = Vec::new();
    for bind in binds {
        match kept.iter().find(|k| k.trigger == bind.trigger) {
            None => kept.push(bind),
            Some(k) if k.app_id == bind.app_id && k.shortcut_id == bind.shortcut_id => {}
            Some(_) => lost.push(bind),
        }
    }
    (kept, lost)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bind_of(app: &str, id: &str, trigger: &str) -> Bind {
        Bind {
            app_id: app.into(),
            shortcut_id: id.into(),
            trigger: Trigger::parse(trigger).unwrap(),
        }
    }

    #[test]
    fn a_taken_key_goes_to_the_first_shortcut() {
        let (kept, lost) = dedupe(vec![
            bind_of("a", "one", "CTRL+x"),
            bind_of("b", "two", "CTRL+x"),
            bind_of("b", "three", "ctrl+y"),
        ]);
        assert_eq!(
            kept,
            [
                bind_of("a", "one", "CTRL+x"),
                bind_of("b", "three", "CTRL+y")
            ]
        );
        assert_eq!(lost, [bind_of("b", "two", "CTRL+x")]);
    }

    #[test]
    fn two_sessions_of_one_shortcut_share_the_bind() {
        let (kept, lost) = dedupe(vec![
            bind_of("a", "one", "CTRL+x"),
            bind_of("a", "one", "CTRL+x"),
        ]);
        assert_eq!(kept.len(), 1);
        assert!(lost.is_empty());
    }
}
