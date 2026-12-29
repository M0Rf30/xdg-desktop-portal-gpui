//! `org.freedesktop.impl.portal.ScreenCast`: sharing screens and windows over PipeWire.
//!
//! The user picks sources in a dialog and the backend publishes them as PipeWire nodes. Which
//! backend does the publishing depends on the compositor, decided once by [`backend`]:
//!
//! * [`mutter`]: niri implements GNOME's private APIs on the session bus, so when
//!   `org.gnome.Mutter.ScreenCast` has an owner the flow is the one xdg-desktop-portal-gnome
//!   uses: a `org.gnome.Mutter.ScreenCast` session records the sources (`RecordMonitor`,
//!   `RecordWindow`, `RecordVirtual`), `Start` makes the compositor publish the nodes, and
//!   their ids come back through `PipeWireStreamAdded`. Monitors are listed by
//!   `org.gnome.Mutter.DisplayConfig`, windows by `org.gnome.Shell.Introspect`.
//! * [`wayland`]: anywhere else (sway, Hyprland, ...) the standard capture protocols are
//!   used: monitors from `wl_output`/`xdg-output`, windows from
//!   `ext-foreign-toplevel-list-v1`, frames from [`crate::capture`], each source published
//!   as a node of its own by [`crate::pipewire_stream`]. That offers monitors, and windows
//!   when the compositor has the `ext` capture protocols; no virtual monitors, and the cursor
//!   is hidden or embedded in the frames, never sent as metadata.
//!
//! Persistence needs no storage here ([`restore`]): the `restore_data` this backend hands out
//! names the monitors and windows by what identifies them (display identity or connector, app
//! id and title), and the frontend keeps it. A later `Start` with that data skips the dialog
//! when every source still exists.
//!
//! The session registry ([`session`]) is shared with `RemoteDesktop`
//! ([`super::remote_desktop`]): the frontend runs `SelectSources` on a remote-desktop session
//! and never calls `Start` here for it, so that interface's `Start` asks for the sources in the
//! same dialog as the device permission and starts the cast through [`start_sources`].

mod mutter;
mod picker;
mod restore;
mod session;
mod wayland;

use std::{collections::HashMap, sync::OnceLock};

use zbus::{
    Array, Connection, OwnedObjectPath, OwnedVariant, Structure, Variant, message::Header,
    zvariant::Type,
};

pub(super) use self::restore::{decode_restore, encode_restore};
pub(in crate::portals) use self::session::closed_by_compositor;
pub(super) use self::session::{Sessions, State, lock, open_session};
use self::{
    picker::{Pick, Picker, Spec, items},
    restore::{Restored, restore},
    session::Selection,
};
use crate::{
    bridge::{Ui, unblock},
    capture, desktop,
    dialog::{self, Unavailable},
    frontend,
    request::{self, Results},
};

/// Source types, as in the portal's `types` option.
const MONITOR: u32 = 1;
const WINDOW: u32 = 2;
const VIRTUAL: u32 = 4;

/// Portal cursor modes: hidden, embedded, metadata.
const CURSOR_HIDDEN: u32 = 1;
const CURSOR_EMBEDDED: u32 = 2;
const CURSOR_METADATA: u32 = 4;

/// Who wrote `restore_data` and in which layout, so data from another backend is ignored.
const RESTORE_PROVIDER: &str = "GPUI";
const RESTORE_VERSION: u32 = 1;

/// What the frontend reads in `version`.
const VERSION: u32 = 6;

type Properties<'a> = HashMap<&'a str, Variant<'a>>;
type Dict = HashMap<String, OwnedVariant>;

// How sources are published

/// What publishes the PipeWire nodes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Backend {
    /// The compositor's GNOME screen cast API, see [`mutter`].
    Mutter,
    /// The Wayland capture protocols, see [`wayland`]; windows when `toplevels`.
    Wayland { toplevels: bool },
}

impl Backend {
    /// The backend to use: the GNOME API when something serves it, else Wayland capture when
    /// the compositor can capture monitors; `None` when there is no way to record anything.
    fn select(mutter_served: bool, support: capture::Support) -> Option<Self> {
        if mutter_served {
            Some(Backend::Mutter)
        } else if support.outputs {
            Some(Backend::Wayland {
                toplevels: support.toplevels,
            })
        } else {
            None
        }
    }

    /// The cursor modes the backend offers: all of them for the GNOME API, which has
    /// metadata; hidden or painted into the frames for Wayland capture.
    fn cursor_modes(self) -> u32 {
        match self {
            Backend::Mutter => CURSOR_HIDDEN | CURSOR_EMBEDDED | CURSOR_METADATA,
            Backend::Wayland { .. } => CURSOR_HIDDEN | CURSOR_EMBEDDED,
        }
    }

    /// The source types the backend records.
    async fn source_types(self) -> u32 {
        match self {
            Backend::Mutter => mutter::available_source_types().await,
            Backend::Wayland { toplevels } => wayland::source_types(toplevels),
        }
    }

    /// Current monitors and windows.
    async fn inventory(self, connection: &Connection) -> (Vec<Monitor>, Vec<Toplevel>) {
        match self {
            Backend::Mutter => mutter::inventory(connection).await,
            Backend::Wayland { toplevels } => wayland::inventory(toplevels).await,
        }
    }
}

/// The backend of this compositor, asked once. A compositor that cannot record anything is
/// asked again next time.
async fn backend() -> Option<Backend> {
    static BACKEND: OnceLock<Backend> = OnceLock::new();
    if let Some(backend) = BACKEND.get() {
        return Some(*backend);
    }
    let mutter_served = mutter::present().await;
    let support = if mutter_served {
        capture::Support::default()
    } else {
        unblock(capture::support).await
    };
    match Backend::select(mutter_served, support) {
        Some(backend) => {
            log::info!("screen casts use {backend:?}");
            Some(*BACKEND.get_or_init(|| backend))
        }
        None => {
            log::warn!("the compositor offers no way to capture the screen");
            None
        }
    }
}

// What can be shared

/// A monitor the compositor can record.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct Monitor {
    /// What `RecordMonitor` takes, and what Wayland capture names the output by.
    pub connector: String,
    /// Identity that survives a replug into another port where the compositor tells one
    /// (vendor, product and serial); the connector otherwise.
    key: String,
    name: String,
    detail: String,
}

/// How a compositor names a window.
#[derive(Clone, Debug, PartialEq)]
pub(super) enum WindowId {
    /// The id of `org.gnome.Shell.Introspect`, which niri numbers its windows with.
    Mutter(u64),
    /// The `ext_foreign_toplevel_handle_v1.identifier`.
    Foreign(String),
}

/// A window the compositor can record.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct Toplevel {
    pub id: WindowId,
    /// Desktop ID without `.desktop`.
    pub app_id: String,
    pub title: String,
}

#[derive(Clone, Debug, PartialEq)]
pub(super) enum Source {
    Monitor(Monitor),
    Window(Toplevel),
    Virtual,
}

impl Source {
    fn kind(&self) -> u32 {
        match self {
            Source::Monitor(_) => MONITOR,
            Source::Window(_) => WINDOW,
            Source::Virtual => VIRTUAL,
        }
    }
}

fn string(dict: &Dict, key: &str) -> Option<String> {
    dict.get(key)
        .and_then(|v| String::try_from(v.try_clone().ok()?).ok())
}

/// The boolean option `key`; false when it is absent or something else.
pub(super) fn boolean(dict: &Dict, key: &str) -> bool {
    dict.get(key)
        .and_then(|v| bool::try_from(v.try_clone().ok()?).ok())
        .unwrap_or(false)
}

fn pair(dict: &Dict, key: &str) -> Option<(i32, i32)> {
    let value = Variant::from(dict.get(key)?.try_clone().ok()?);
    value.downcast::<(i32, i32)>().ok()
}

/// The `u` option `key`, when there is one.
pub(super) fn option_u32(options: &HashMap<String, OwnedVariant>, key: &str) -> Option<u32> {
    options
        .get(key)
        .and_then(|v| u32::try_from(v.try_clone().ok()?).ok())
}

pub(super) fn variant<'a>(value: impl Into<Variant<'a>>) -> OwnedVariant {
    OwnedVariant::try_from(value.into()).expect("a value without file descriptors")
}

// Streams

/// One stream of a started cast.
pub(super) struct Stream {
    pub node: u32,
    pub source: Source,
    /// The monitor's size in the compositor's coordinate space; what a remote-desktop client
    /// addresses absolute positions in.
    pub size: Option<(i32, i32)>,
    props: Dict,
}

impl Stream {
    /// What the compositor calls this stream, for pairing it with a remote-desktop region.
    pub fn mapping_id(&self) -> Option<String> {
        string(&self.props, "mapping_id")
    }
}

/// Starts a cast of `sources` for the session `session_handle` and keeps it with the
/// session, so closing either ends both. `None` (logged) when it cannot be started or the
/// session went away meanwhile.
pub(super) async fn start_sources(
    connection: &Connection,
    sessions: &Sessions,
    session_handle: &OwnedObjectPath,
    sources: &[Source],
    cursor_mode: u32,
) -> Option<Vec<Stream>> {
    match backend().await? {
        Backend::Mutter => {
            mutter::start(connection, sessions, session_handle, sources, cursor_mode).await
        }
        Backend::Wayland { .. } => {
            wayland::start(connection, sessions, session_handle, sources, cursor_mode).await
        }
    }
}

/// `a(ua{sv})`, what the frontend reads as `streams`.
pub(super) fn streams_value(streams: &[Stream]) -> zbus::Result<OwnedVariant> {
    let element = <(u32, HashMap<String, OwnedVariant>)>::SIGNATURE;
    let mut array = Array::new(element);
    for stream in streams {
        let props: HashMap<String, Variant<'_>> = stream
            .props
            .iter()
            .map(|(k, v)| Ok((k.clone(), Variant::from(v.try_clone()?))))
            .collect::<zbus::Result<_>>()?;
        let entry = Structure::builder()
            .add_field(stream.node)
            .add_field(props)
            .build()?;
        array.append(Variant::Structure(entry))?;
    }
    Variant::Array(array).try_into()
}

// Asking

/// What starting a session needs from the user, or from what they remembered.
pub(super) struct Ask {
    pub app_id: String,
    /// The `parent_window` of the request, which the dialog is shown over.
    pub parent_window: String,
    /// `None` for a remote-desktop session that selected no sources.
    pub select: Option<Selection>,
    /// The device types the app wants to control; 0 for a plain screen cast.
    pub devices: u32,
    /// Whether to offer sharing the clipboard.
    pub clipboard: bool,
    pub persist_mode: u32,
    pub restore: Option<Restored>,
}

/// What the user allowed.
pub(super) struct Answer {
    pub sources: Vec<Source>,
    /// The device types granted, a subset of the ones asked for.
    pub devices: u32,
    /// Whether the user shared the clipboard; never when it was not offered.
    pub clipboard: bool,
    /// The persist mode to hand back: the one asked for when the user agreed to be
    /// remembered, 0 otherwise.
    pub persist_mode: u32,
}

/// Resolves `ask` from what was remembered when that still holds, and with a dialog
/// otherwise. `Ok(None)` when the user cancelled.
pub(super) async fn decide(
    ui: &Ui,
    connection: &Connection,
    ask: Ask,
) -> Result<Option<Answer>, Unavailable> {
    let (monitors, windows) = match (ask.select, backend().await) {
        (Some(_), Some(backend)) => backend.inventory(connection).await,
        _ => (Vec::new(), Vec::new()),
    };
    // The clipboard is as much a permission as the devices: what was remembered must have
    // included it.
    if let Some(saved) = &ask.restore
        && (saved.clipboard || !ask.clipboard)
        && let Some(sources) = restore(saved, ask.devices, ask.select.as_ref(), &monitors, &windows)
    {
        return Ok(Some(Answer {
            sources,
            devices: ask.devices,
            clipboard: ask.clipboard,
            persist_mode: ask.persist_mode,
        }));
    }

    let types = ask.select.map_or(0, |select| select.types);
    let multiple = ask.select.is_some_and(|select| select.multiple);
    let items = unblock(move || items(&monitors, &windows, types)).await;
    let requester = (!ask.app_id.is_empty()).then_some(ask.app_id);
    let requester = match requester {
        Some(id) => Some(unblock(move || desktop::app_info(&id).name).await),
        None => None,
    };
    let spec = Spec {
        items,
        types,
        multiple,
        devices: ask.devices,
        clipboard: ask.clipboard,
        can_remember: ask.persist_mode != 0,
        requester,
    };
    let options = if ask.devices != 0 && types == 0 {
        // A row more for the clipboard.
        let height = if ask.clipboard { 344.0 } else { 288.0 };
        dialog::Options::new(
            rust_i18n::t!("remote_desktop.window_title").into_owned(),
            480.0,
            height,
        )
    } else {
        let title = if ask.devices != 0 {
            rust_i18n::t!("remote_desktop.window_title")
        } else {
            rust_i18n::t!("screencast.window_title")
        };
        dialog::Options::new(title.into_owned(), 520.0, 600.0).resizable()
    };
    let picked = dialog::show(
        ui,
        options.parent(&ask.parent_window),
        move |reply, window, cx| Picker::new(spec, reply, window, cx),
    )
    .await?;
    let Some(Pick {
        sources,
        devices,
        clipboard,
        remember,
    }) = picked
    else {
        return Ok(None);
    };
    Ok(Some(Answer {
        sources,
        devices,
        clipboard,
        persist_mode: if remember { ask.persist_mode } else { 0 },
    }))
}

// The interface

pub struct Portal {
    ui: Ui,
    sessions: Sessions,
}

impl Portal {
    pub fn new(ui: Ui) -> Self {
        ui.run(picker::bind_keys);
        Self {
            ui,
            sessions: Sessions::default(),
        }
    }

    /// The registry `RemoteDesktop` shares.
    pub(super) fn sessions(&self) -> Sessions {
        self.sessions.clone()
    }
}

/// What `SelectSources` options say about the sources; `None` (logged) when the request
/// cannot be served.
async fn selected_sources(options: &HashMap<String, OwnedVariant>) -> Option<Selection> {
    let backend = backend().await;
    let available = match backend {
        Some(backend) => backend.source_types().await,
        None => 0,
    };
    let types = option_u32(options, "types").unwrap_or(MONITOR) & available;
    let cursor_mode = option_u32(options, "cursor_mode").unwrap_or(CURSOR_HIDDEN);
    let cursors = backend.map_or(0, Backend::cursor_modes);
    if types == 0
        || !matches!(
            cursor_mode,
            CURSOR_HIDDEN | CURSOR_EMBEDDED | CURSOR_METADATA
        )
        || cursor_mode & cursors == 0
    {
        log::warn!("unsupported sources ({types}) or cursor mode ({cursor_mode})");
        return None;
    }
    let multiple = options
        .get("multiple")
        .and_then(|v| bool::try_from(v.try_clone().ok()?).ok())
        .unwrap_or(false);
    Some(Selection {
        types,
        multiple,
        cursor_mode,
    })
}

#[zbus::interface(name = "org.freedesktop.impl.portal.ScreenCast")]
impl Portal {
    #[zbus(property, name = "version")]
    fn version(&self) -> u32 {
        VERSION
    }

    #[zbus(property)]
    async fn available_source_types(&self) -> u32 {
        match backend().await {
            Some(backend) => backend.source_types().await,
            None => 0,
        }
    }

    #[zbus(property)]
    async fn available_cursor_modes(&self) -> u32 {
        backend().await.map_or(0, Backend::cursor_modes)
    }

    #[zbus(out_args("response", "results"))]
    async fn create_session(
        &self,
        #[zbus(connection)] connection: &Connection,
        #[zbus(header)] header: Header<'_>,
        handle: OwnedObjectPath,
        session_handle: OwnedObjectPath,
        _app_id: String,
        _options: HashMap<String, OwnedVariant>,
    ) -> (u32, Results) {
        let sessions = self.sessions.clone();
        let connection_for_work = connection.clone();
        let work = async move {
            let session_id = session_handle.to_string();
            if !open_session(
                &connection_for_work,
                &sessions,
                session_handle.clone(),
                State::new(None),
            )
            .await
            {
                return request::failed();
            }
            frontend::owns(
                &connection_for_work,
                &header,
                &session_handle,
                frontend::Kind::Session,
            )
            .await;
            let mut results = Results::new();
            results.insert("session_id".into(), variant(session_id));
            (request::SUCCESS, results)
        };
        request::run(connection, handle, work).await
    }

    #[zbus(out_args("response", "results"))]
    async fn select_sources(
        &self,
        #[zbus(connection)] connection: &Connection,
        handle: OwnedObjectPath,
        session_handle: OwnedObjectPath,
        _app_id: String,
        options: HashMap<String, OwnedVariant>,
    ) -> (u32, Results) {
        let sessions = self.sessions.clone();
        let work = async move {
            let Some(select) = selected_sources(&options).await else {
                return request::failed();
            };
            let persist_mode = option_u32(&options, "persist_mode").unwrap_or(0);
            let restore = options.get("restore_data").and_then(decode_restore);

            let mut sessions = lock(&sessions);
            let Some(state) = sessions.get_mut(&session_handle) else {
                log::warn!("sources selected on unknown session {session_handle}");
                return request::failed();
            };
            state.select = Some(select);
            // A remote-desktop session remembers through `SelectDevices`, which the
            // frontend has already run; it sends no persistence options here.
            if state.remote.is_none() {
                state.persist_mode = persist_mode;
                state.restore = restore;
            }
            (request::SUCCESS, Results::new())
        };
        request::run(connection, handle, work).await
    }

    #[zbus(out_args("response", "results"))]
    async fn start(
        &self,
        #[zbus(connection)] connection: &Connection,
        handle: OwnedObjectPath,
        session_handle: OwnedObjectPath,
        app_id: String,
        parent_window: String,
        _options: HashMap<String, OwnedVariant>,
    ) -> (u32, Results) {
        let ui = self.ui.clone();
        let sessions = self.sessions.clone();
        let connection_for_work = connection.clone();
        let work = async move {
            let connection = connection_for_work;
            let (select, persist_mode, restore) = {
                let sessions = lock(&sessions);
                let Some(state) = sessions.get(&session_handle) else {
                    log::warn!("start of unknown session {session_handle}");
                    return request::failed();
                };
                if state.remote.is_some() {
                    log::warn!("session {session_handle} belongs to RemoteDesktop");
                    return request::failed();
                }
                if state.cast.is_some() {
                    log::warn!("session {session_handle} is already started");
                    return request::failed();
                }
                let Some(select) = state.select else {
                    log::warn!("session {session_handle} has no sources selected");
                    return request::failed();
                };
                (select, state.persist_mode, state.restore.clone())
            };

            let ask = Ask {
                app_id,
                parent_window,
                select: Some(select),
                devices: 0,
                clipboard: false,
                persist_mode,
                restore,
            };
            let Answer {
                sources,
                persist_mode,
                ..
            } = match dialog::answered(decide(&ui, &connection, ask).await) {
                Ok(answer) => answer,
                Err(response) => return response,
            };
            let Some(streams) = start_sources(
                &connection,
                &sessions,
                &session_handle,
                &sources,
                select.cursor_mode,
            )
            .await
            else {
                return request::failed();
            };

            let mut results = Results::new();
            match streams_value(&streams) {
                Ok(value) => {
                    results.insert("streams".into(), value);
                }
                Err(e) => {
                    log::warn!("cannot describe the streams: {e}");
                    return request::failed();
                }
            }
            if persist_mode != 0 {
                match encode_restore(0, false, &sources) {
                    Ok(data) => {
                        results.insert("persist_mode".into(), variant(persist_mode));
                        results.insert("restore_data".into(), data);
                    }
                    Err(e) => log::warn!("cannot remember the selection: {e}"),
                }
            }
            (request::SUCCESS, results)
        };
        request::run(connection, handle, work).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn support(outputs: bool, toplevels: bool) -> capture::Support {
        capture::Support { outputs, toplevels }
    }

    #[test]
    fn the_gnome_api_wins_whenever_something_serves_it() {
        assert_eq!(
            Backend::select(true, capture::Support::default()),
            Some(Backend::Mutter)
        );
        assert_eq!(
            Backend::select(true, support(true, true)),
            Some(Backend::Mutter)
        );
    }

    #[test]
    fn without_it_wayland_capture_is_used_and_windows_depend_on_the_protocols() {
        assert_eq!(
            Backend::select(false, support(true, false)),
            Some(Backend::Wayland { toplevels: false })
        );
        assert_eq!(
            Backend::select(false, support(true, true)),
            Some(Backend::Wayland { toplevels: true })
        );
    }

    #[test]
    fn a_compositor_that_cannot_capture_monitors_has_no_backend() {
        assert_eq!(Backend::select(false, capture::Support::default()), None);
        // Windows alone are not enough: the dialog and restore start from monitors.
        assert_eq!(Backend::select(false, support(false, true)), None);
    }

    #[test]
    fn wayland_capture_offers_no_metadata_cursor() {
        let wayland = Backend::Wayland { toplevels: true };
        assert_eq!(wayland.cursor_modes(), CURSOR_HIDDEN | CURSOR_EMBEDDED);
        assert_eq!(
            Backend::Mutter.cursor_modes(),
            CURSOR_HIDDEN | CURSOR_EMBEDDED | CURSOR_METADATA
        );
    }

    #[test]
    fn wayland_capture_offers_monitors_and_windows_but_never_virtual_ones() {
        assert_eq!(wayland::source_types(false), MONITOR);
        assert_eq!(wayland::source_types(true), MONITOR | WINDOW);
    }
}
