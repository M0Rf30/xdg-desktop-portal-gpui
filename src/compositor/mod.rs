//! Which compositor the session runs, and clients for the IPC of those that have one.
//!
//! The portals prefer what every Wayland compositor can offer (protocols such as
//! `ext-image-copy-capture-v1` or `zwlr_foreign_toplevel_manager_v1`) and use a compositor's
//! own IPC only for what no protocol covers: niri's screenshot actions and window layout,
//! the binds of the GlobalShortcuts portal on niri, sway and Hyprland.
//!
//! Detection reads the portal's own environment on every call, so it sees what the session
//! had exported to the user manager when the portal was started, not what it imports later;
//! then it looks for the IPC sockets in the runtime directory.

pub mod hyprland;
pub mod sway;

use std::{path::PathBuf, time::Duration};

/// How long a request to a compositor's IPC may take before it counts as failed.
pub const IPC_TIMEOUT: Duration = Duration::from_secs(5);

/// The compositors with backends of their own. Anything else gets the protocol-only paths.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Compositor {
    Niri,
    Hyprland,
    Sway,
    Other,
}

impl Compositor {
    pub fn name(self) -> &'static str {
        match self {
            Compositor::Niri => "niri",
            Compositor::Hyprland => "Hyprland",
            Compositor::Sway => "sway",
            Compositor::Other => "another compositor",
        }
    }
}

/// The running compositor: by its IPC socket variable, then by `XDG_CURRENT_DESKTOP`.
pub fn current() -> Compositor {
    if niri_socket().is_some() {
        return Compositor::Niri;
    }
    if hyprland::instance().is_some() {
        return Compositor::Hyprland;
    }
    if sway::socket().is_some() {
        return Compositor::Sway;
    }
    from_desktops(&var("XDG_CURRENT_DESKTOP").unwrap_or_default())
}

/// The compositor named by an `XDG_CURRENT_DESKTOP` value (`niri`, `Hyprland`, `sway:wlroots`).
fn from_desktops(desktops: &str) -> Compositor {
    for desktop in desktops.split(':').map(str::to_ascii_lowercase) {
        match desktop.as_str() {
            "niri" => return Compositor::Niri,
            "hyprland" => return Compositor::Hyprland,
            "sway" => return Compositor::Sway,
            _ => {}
        }
    }
    Compositor::Other
}

/// niri's IPC socket, `$NIRI_SOCKET`.
pub fn niri_socket() -> Option<PathBuf> {
    var("NIRI_SOCKET").map(PathBuf::from)
}

/// A non-empty environment variable.
fn var(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.is_empty())
}

/// `$XDG_RUNTIME_DIR`, or `/run/user/<uid>`.
fn runtime_dir() -> PathBuf {
    var("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(format!("/run/user/{}", nix::unistd::getuid())))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn desktops_name_the_compositor() {
        assert_eq!(from_desktops("niri"), Compositor::Niri);
        assert_eq!(from_desktops("Hyprland"), Compositor::Hyprland);
        assert_eq!(from_desktops("sway:wlroots"), Compositor::Sway);
        assert_eq!(from_desktops("mandara:niri"), Compositor::Niri);
        assert_eq!(from_desktops("river"), Compositor::Other);
        assert_eq!(from_desktops(""), Compositor::Other);
    }
}
