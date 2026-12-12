//! The compositor-specific half of GlobalShortcuts, behind one type the portal uses.
//!
//! [`Backend::start`] looks at the running compositor once. Whatever it is, the portal then
//! does the same four things: [`Backend::set`] makes a list of binds the complete set and
//! says which the compositor refused, the receiver [`Backend::start`] returns yields the
//! refusals that come later (a niri config reload that failed, a sway reload that now clashes
//! with the user's binds), [`Backend::mode`] says whether key releases are told, and
//! [`Backend::hint`] has a line for the dialog when the setup needs something from the user.

use std::{borrow::Cow, path::PathBuf};

use futures::channel::mpsc as async_mpsc;

use super::{
    Bind, Mode, args, hyprland,
    niri::{self, Niri},
    runtime::Runtime,
    sway,
};
use crate::compositor::{self, Compositor};

/// What the shortcuts dialog tells the user about the setup.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Hint {
    /// The explanation, in the UI language.
    pub message: String,
    /// A line to copy (a config line), when there is one.
    pub line: Option<String>,
}

impl Hint {
    /// The height the dialog needs for the hint, in pixels.
    pub fn height(&self) -> f32 {
        if self.line.is_some() { 120.0 } else { 80.0 }
    }
}

pub enum Backend {
    /// niri: a file its config includes.
    Niri(Niri),
    /// sway or Hyprland: binds over IPC.
    Ipc {
        runtime: Runtime,
        compositor: Compositor,
        /// The binary the binds run; a path the compositor's parser cannot carry disables
        /// the backend.
        exe: PathBuf,
    },
    /// A compositor the portal has no way to bind keys on.
    Unsupported(Compositor),
}

impl Backend {
    /// Starts the backend of the running compositor. The receiver yields binds the compositor
    /// refused after the request that made them was answered.
    pub fn start() -> (Self, async_mpsc::UnboundedReceiver<Vec<Bind>>) {
        let compositor = compositor::current();
        let exe = super::executable();
        match compositor {
            Compositor::Niri => {
                let (niri, late) = Niri::start(super::file());
                (Self::Niri(niri), late)
            }
            Compositor::Sway => {
                let (runtime, late) = sway::start(&exe);
                (
                    Self::Ipc {
                        runtime,
                        compositor,
                        exe,
                    },
                    late,
                )
            }
            Compositor::Hyprland => {
                let (runtime, late) = hyprland::start(&exe);
                (
                    Self::Ipc {
                        runtime,
                        compositor,
                        exe,
                    },
                    late,
                )
            }
            Compositor::Other => {
                // No sender: the stream of late refusals is empty and ends at once.
                let (_, late) = async_mpsc::unbounded();
                (Self::Unsupported(compositor), late)
            }
        }
    }

    /// The compositor this backend binds on.
    pub fn compositor(&self) -> Compositor {
        match self {
            Self::Niri(_) => Compositor::Niri,
            Self::Ipc { compositor, .. } | Self::Unsupported(compositor) => *compositor,
        }
    }

    /// Whether shortcuts can be bound at all.
    pub fn available(&self) -> bool {
        !matches!(self, Self::Unsupported(_))
    }

    /// Makes `binds` the complete set the compositor has; returns those it refused.
    pub async fn set(&self, binds: Vec<Bind>) -> Vec<Bind> {
        match self {
            Self::Niri(niri) => niri.set(binds).await,
            Self::Ipc { runtime, .. } => runtime.set(binds).await,
            Self::Unsupported(_) => binds,
        }
    }

    /// Whether the compositor tells key releases. niri's answer is known after the first
    /// [`Backend::set`].
    pub fn mode(&self) -> Mode {
        match self {
            Self::Niri(niri) => niri.mode(),
            Self::Ipc { .. } | Self::Unsupported(_) => Mode::PressRelease,
        }
    }

    /// What the dialog should say about the setup, if anything. Blocking: it may read files.
    pub fn hint(&self) -> Option<Hint> {
        match self {
            Self::Niri(_) => niri::missing_include(&super::file()).map(|line| Hint {
                message: rust_i18n::t!("global_shortcuts.missing_include").into_owned(),
                line: Some(line),
            }),
            Self::Ipc {
                compositor, exe, ..
            } => args::plain_path(exe).is_none().then(|| Hint {
                message: rust_i18n::t!(
                    "global_shortcuts.unusual_path",
                    compositor = compositor.name(),
                    path = exe.display().to_string()
                )
                .into_owned(),
                line: None,
            }),
            Self::Unsupported(_) => None,
        }
    }

    /// An application or shortcut id as a bind of this backend reports it back.
    pub fn decode<'a>(&self, arg: &'a str) -> Cow<'a, str> {
        match self {
            Self::Ipc { .. } => Cow::Owned(args::decode(arg)),
            Self::Niri(_) | Self::Unsupported(_) => Cow::Borrowed(arg),
        }
    }
}
