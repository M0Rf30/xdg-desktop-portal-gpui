//! `org.freedesktop.impl.portal.Clipboard`: letting a remote-desktop session read and set the
//! user's clipboard.
//!
//! The interface has no sessions of its own. `RequestClipboard` marks a remote-desktop
//! session before it starts; `Start` then asks the user (the dialog is the screen cast
//! one's, see [`super::screencast::decide`]) and, when they agree, calls [`enable`], which
//! connects the session to the compositor's clipboard through [`crate::data_control`]. From
//! then on the calls below find that connection in the session, and the connection's events
//! go out as the interface's signals. Without the user's consent there is no connection, so
//! every call but `RequestClipboard` is refused.

use std::{collections::HashMap, sync::Arc};

use futures::{StreamExt, channel::mpsc::UnboundedReceiver, executor::block_on};
use zbus::{
    Connection, ObjectPath, OwnedFd, OwnedObjectPath, OwnedVariant, Variant, fdo,
    object_server::SignalEmitter,
};

use super::screencast::{Sessions, lock};
use crate::{
    OBJECT_PATH,
    bridge::unblock,
    data_control::{self, Announcement, Clipboard, Event},
};

/// What the frontend reads in `version`.
const VERSION: u32 = 1;

/// Whether the compositor lets a client reach the clipboard, which decides if the user is
/// offered to share it at all.
pub(super) async fn available() -> bool {
    unblock(data_control::available).await
}

/// Connects the session `session` to the clipboard, and starts turning what happens there
/// into signals. `None` (after logging why) when the compositor does not answer; the session
/// then goes on without a clipboard.
pub(super) async fn enable(
    connection: &Connection,
    session: &OwnedObjectPath,
) -> Option<Arc<Clipboard>> {
    match unblock(Clipboard::connect).await {
        Ok((clipboard, events)) => {
            forward(connection.clone(), session.clone(), events);
            Some(Arc::new(clipboard))
        }
        Err(e) => {
            log::warn!("cannot share the clipboard of {session}: {e}");
            None
        }
    }
}

/// Emits the signals for `events` until the clipboard is dropped. A thread of its own, like
/// the other background listeners: nothing here waits on anything but the next event.
fn forward(connection: Connection, session: OwnedObjectPath, mut events: UnboundedReceiver<Event>) {
    let spawned = std::thread::Builder::new()
        .name("clipboard-signals".into())
        .spawn(move || {
            block_on(async move {
                let emitter = match SignalEmitter::new(&connection, OBJECT_PATH) {
                    Ok(emitter) => emitter,
                    Err(e) => {
                        log::warn!("cannot emit the clipboard signals: {e}");
                        return;
                    }
                };
                while let Some(event) = events.next().await {
                    let sent = match event {
                        Event::OwnerChanged(announcement) => {
                            let options = owner_options(&announcement);
                            Portal::selection_owner_changed(&emitter, session.as_ref(), options)
                                .await
                        }
                        Event::Transfer { mime_type, serial } => {
                            Portal::selection_transfer(
                                &emitter,
                                session.as_ref(),
                                &mime_type,
                                serial,
                            )
                            .await
                        }
                    };
                    if let Err(e) = sent {
                        log::warn!("cannot tell {session} about its clipboard: {e}");
                    }
                }
            });
        });
    if let Err(e) = spawned {
        log::warn!("cannot start the clipboard signal thread: {e}");
    }
}

/// The `options` of `SelectionOwnerChanged`.
fn owner_options(announcement: &Announcement) -> HashMap<&'static str, Variant<'_>> {
    HashMap::from([
        ("mime_types", Variant::from(announcement.mime_types.clone())),
        (
            "session_is_owner",
            Variant::from(announcement.session_is_owner),
        ),
    ])
}

/// The `mime_types` of `SetSelection`'s options; none when the key is missing, which unsets
/// the selection.
fn mime_types(options: &HashMap<String, OwnedVariant>) -> fdo::Result<Vec<String>> {
    let Some(value) = options.get("mime_types") else {
        return Ok(Vec::new());
    };
    let value = value
        .try_clone()
        .map_err(|e| fdo::Error::InvalidArgs(format!("mime_types: {e}")))?;
    Vec::<String>::try_from(value)
        .map_err(|_| fdo::Error::InvalidArgs("mime_types is not an array of strings".into()))
}

pub struct Portal {
    sessions: Sessions,
}

impl Portal {
    pub fn new(sessions: Sessions) -> Self {
        Self { sessions }
    }

    /// The clipboard of `session`, if it is a started remote-desktop session whose user
    /// shared it.
    fn clipboard(&self, session: &OwnedObjectPath) -> fdo::Result<Arc<Clipboard>> {
        let sessions = lock(&self.sessions);
        let remote = sessions
            .get(session)
            .and_then(|state| state.remote.as_ref())
            .ok_or_else(|| {
                fdo::Error::Failed(format!("{session} is not a remote desktop session"))
            })?;
        remote.clipboard.clone().ok_or_else(|| {
            fdo::Error::AccessDenied("the clipboard is not shared with this session".into())
        })
    }
}

fn failed(e: data_control::Error) -> fdo::Error {
    fdo::Error::Failed(e.to_string())
}

#[zbus::interface(name = "org.freedesktop.impl.portal.Clipboard")]
impl Portal {
    #[zbus(property, name = "version")]
    fn version(&self) -> u32 {
        VERSION
    }

    async fn request_clipboard(
        &self,
        session_handle: OwnedObjectPath,
        _options: HashMap<String, OwnedVariant>,
    ) -> fdo::Result<()> {
        let mut sessions = lock(&self.sessions);
        let remote = sessions
            .get_mut(&session_handle)
            .and_then(|state| state.remote.as_mut())
            .ok_or_else(|| {
                fdo::Error::Failed(format!("{session_handle} is not a remote desktop session"))
            })?;
        remote.request_clipboard().map_err(fdo::Error::Failed)
    }

    async fn set_selection(
        &self,
        session_handle: OwnedObjectPath,
        options: HashMap<String, OwnedVariant>,
    ) -> fdo::Result<()> {
        let mime_types = mime_types(&options)?;
        self.clipboard(&session_handle)?
            .set_selection(mime_types)
            .map_err(failed)
    }

    #[zbus(out_args("fd"))]
    async fn selection_write(
        &self,
        session_handle: OwnedObjectPath,
        serial: u32,
    ) -> fdo::Result<OwnedFd> {
        let clipboard = self.clipboard(&session_handle)?;
        let fd = clipboard.selection_write(serial).await.map_err(failed)?;
        Ok(fd.into())
    }

    async fn selection_write_done(
        &self,
        session_handle: OwnedObjectPath,
        serial: u32,
        success: bool,
    ) -> fdo::Result<()> {
        self.clipboard(&session_handle)?
            .selection_write_done(serial, success)
            .map_err(failed)
    }

    #[zbus(out_args("fd"))]
    async fn selection_read(
        &self,
        session_handle: OwnedObjectPath,
        mime_type: String,
    ) -> fdo::Result<OwnedFd> {
        let clipboard = self.clipboard(&session_handle)?;
        let fd = clipboard.selection_read(mime_type).await.map_err(failed)?;
        Ok(fd.into())
    }

    #[zbus(signal)]
    async fn selection_owner_changed(
        emitter: &SignalEmitter<'_>,
        session_handle: ObjectPath<'_>,
        options: HashMap<&str, Variant<'_>>,
    ) -> zbus::Result<()>;

    #[zbus(signal)]
    async fn selection_transfer(
        emitter: &SignalEmitter<'_>,
        session_handle: ObjectPath<'_>,
        mime_type: &str,
        serial: u32,
    ) -> zbus::Result<()>;
}
