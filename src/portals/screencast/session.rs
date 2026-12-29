//! The portal sessions of ScreenCast and RemoteDesktop: the registry they share, what a
//! session holds while it runs, and how it ends, from the frontend's side (`Close`) or the
//! compositor's (a window closed, an output was unplugged).

use std::{
    collections::HashMap,
    sync::{Arc, Mutex, MutexGuard},
};

use zbus::{Connection, OwnedObjectPath, object_server::SignalEmitter};

use super::{super::remote_desktop::Remote, mutter};
use crate::{bridge::unblock, frontend, pipewire_stream::Producer};

use super::restore::Restored;

/// What `SelectSources` asked for.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Selection {
    pub types: u32,
    pub multiple: bool,
    pub cursor_mode: u32,
}

/// What a started session holds to keep its sources running.
pub(crate) enum Cast {
    /// A session of the GNOME screen cast API, which the compositor publishes the nodes of.
    Mutter(mutter::Cast),
    /// One PipeWire node per source, fed by Wayland capture. Dropping a producer destroys
    /// its node and ends its capture.
    Wayland(Vec<Producer>),
}

pub(crate) struct State {
    /// `None` until `SelectSources`.
    pub select: Option<Selection>,
    pub persist_mode: u32,
    pub restore: Option<Restored>,
    pub(super) cast: Option<Cast>,
    /// Present for a remote-desktop session, which the frontend drives through
    /// `RemoteDesktop` only.
    pub remote: Option<Remote>,
}

impl State {
    pub fn new(remote: Option<Remote>) -> Self {
        Self {
            select: None,
            persist_mode: 0,
            restore: None,
            cast: None,
            remote,
        }
    }
}

/// Every portal session by handle.
pub(crate) type Sessions = Arc<Mutex<HashMap<OwnedObjectPath, State>>>;

/// Locks the registry; a panic elsewhere does not make it unusable.
pub(crate) fn lock(sessions: &Sessions) -> MutexGuard<'_, HashMap<OwnedObjectPath, State>> {
    sessions.lock().unwrap_or_else(|e| e.into_inner())
}

/// Takes a session's state apart for closing: the remote-desktop devices go first (held keys
/// and buttons are released and the virtual devices destroyed), then the cast is returned to
/// be stopped.
async fn dispose(state: State) -> Option<Cast> {
    if let Some(remote) = state.remote {
        // Dropping the injector waits for its thread.
        unblock(move || drop(remote)).await;
    }
    state.cast
}

/// Stops the sources of a closed portal session.
async fn stop(cast: Cast) {
    match cast {
        Cast::Mutter(cast) => mutter::stop(cast).await,
        // Dropping a producer joins the threads of its node.
        Cast::Wayland(producers) => unblock(move || drop(producers)).await,
    }
}

/// Exports a new session object at `session_handle` and registers `state` for it. `false`
/// when it could not be made, after logging why.
pub(crate) async fn open_session(
    connection: &Connection,
    sessions: &Sessions,
    session_handle: OwnedObjectPath,
    state: State,
) -> bool {
    let object = Session {
        handle: session_handle.clone(),
        sessions: sessions.clone(),
    };
    match connection.object_server().at(&session_handle, object).await {
        Ok(None) => {}
        Ok(Some(_)) => {
            log::warn!("session {session_handle} already exists");
            return false;
        }
        Err(e) => {
            log::warn!("cannot export session {session_handle}: {e}");
            return false;
        }
    }
    lock(sessions).insert(session_handle, state);
    true
}

/// The `org.freedesktop.impl.portal.Session` object the frontend closes.
struct Session {
    handle: OwnedObjectPath,
    sessions: Sessions,
}

#[zbus::interface(name = "org.freedesktop.impl.portal.Session")]
impl Session {
    async fn close(&self, #[zbus(connection)] connection: &Connection) {
        frontend::forget(&self.handle);
        let state = lock(&self.sessions).remove(&self.handle);
        if let Some(state) = state
            && let Some(cast) = dispose(state).await
        {
            stop(cast).await;
        }
        if let Err(e) = connection
            .object_server()
            .remove::<Self, _>(&self.handle)
            .await
        {
            log::debug!("session {} already gone: {e}", self.handle);
        }
    }

    #[zbus(property, name = "version")]
    fn version(&self) -> u32 {
        1
    }

    #[zbus(signal)]
    async fn closed(emitter: &SignalEmitter<'_>) -> zbus::Result<()>;
}

/// The compositor ended the session by itself (a window closed, an output went away, niri
/// quit its cast): tell the frontend and forget it.
pub(in crate::portals) async fn closed_by_compositor(
    connection: &Connection,
    sessions: &Sessions,
    handle: &OwnedObjectPath,
) {
    let Some(state) = lock(sessions).remove(handle) else {
        return;
    };
    // The compositor already ended the cast; what is left to release is the input devices
    // (and, for Wayland capture, the nodes of the sources that are still running).
    if let Some(cast) = dispose(state).await {
        stop_ended(cast).await;
    }
    match SignalEmitter::new(connection, handle.clone()) {
        Ok(emitter) => {
            if let Err(e) = Session::closed(&emitter).await {
                log::warn!("cannot tell the frontend that {handle} closed: {e}");
            }
        }
        Err(e) => log::warn!("cannot emit Closed for {handle}: {e}"),
    }
    if let Err(e) = connection
        .object_server()
        .remove::<Session, _>(handle)
        .await
    {
        log::debug!("session {handle} already gone: {e}");
    }
}

/// Releases what a cast that ended by itself still holds. A GNOME session needs nothing
/// more; the nodes of Wayland capture are destroyed.
async fn stop_ended(cast: Cast) {
    if let Cast::Wayland(producers) = cast {
        unblock(move || drop(producers)).await;
    }
}
