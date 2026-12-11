//! `org.freedesktop.impl.portal.ScreenCast`: sharing screens and windows over PipeWire.
//!
//! niri implements GNOME's private APIs on the session bus, so the flow is the one
//! xdg-desktop-portal-gnome uses: the user picks sources in a dialog, a
//! `org.gnome.Mutter.ScreenCast` session records them (`RecordMonitor`, `RecordWindow`,
//! `RecordVirtual`), `Start` makes the compositor publish PipeWire nodes, and the node ids
//! come back through `PipeWireStreamAdded`. Monitors are listed by
//! `org.gnome.Mutter.DisplayConfig`, windows by `org.gnome.Shell.Introspect`.
//!
//! Persistence needs no storage here: the `restore_data` this backend hands out names the
//! monitors and windows by what identifies them (display identity, app id and title), and
//! the frontend keeps it. A later `Start` with that data skips the dialog when every source
//! still exists.
//!
//! The session registry is shared with `RemoteDesktop` ([`super::remote_desktop`]): the
//! frontend runs `SelectSources` on a remote-desktop session and never calls `Start` here for
//! it, so that interface's `Start` asks for the sources in the same dialog as the device
//! permission and starts the cast through [`start_sources`].

use std::{
    collections::HashMap,
    path::PathBuf,
    pin::pin,
    sync::{Arc, Mutex, MutexGuard, OnceLock},
    time::Duration,
};

use futures::{
    StreamExt,
    channel::oneshot,
    executor::block_on,
    future::{Either, join, select},
};
use gpui::{
    Context, Div, FocusHandle, InteractiveElement, IntoElement, KeyBinding, ParentElement, Render,
    ScrollHandle, SharedString, Stateful, StatefulInteractiveElement, Styled, Window, actions, div,
    prelude::FluentBuilder, px,
};
use zbus::{
    Array, Connection, OwnedObjectPath, OwnedVariant, Structure, Variant,
    object_server::SignalEmitter, proxy, zvariant::Type,
};

use super::{
    remote_desktop::{KEYBOARD, POINTER, Remote},
    screenshot::sleep,
};
use crate::{
    APP_ID,
    bridge::{Ui, unblock},
    desktop,
    dialog::{self, Cancel, Confirm, Reply},
    request::{self, Results},
    theme::Theme,
    widgets::{self, Kind},
};

actions!(screencast, [SelectPrevious, SelectNext, Toggle]);

/// One context string: a second `key_context()` call would replace the dialog root's.
const KEY_CONTEXT: &str = "PortalDialog ScreenCast";
/// The part of the context that the picker's own key bindings match.
const BINDINGS: &str = "ScreenCast";

/// Source types, as in the portal's `types` option.
const MONITOR: u32 = 1;
const WINDOW: u32 = 2;
const VIRTUAL: u32 = 4;

/// Portal cursor modes: hidden, embedded, metadata.
const CURSOR_HIDDEN: u32 = 1;
const CURSOR_MODES: u32 = 1 | 2 | 4;

/// Who wrote `restore_data` and in which layout, so data from another backend is ignored.
const RESTORE_PROVIDER: &str = "GPUI";
const RESTORE_VERSION: u32 = 1;

/// How long the compositor gets to publish the PipeWire nodes after `Start`.
const STREAM_TIMEOUT: Duration = Duration::from_secs(10);

/// What the frontend reads in `version`.
const VERSION: u32 = 6;

type Properties<'a> = HashMap<&'a str, Variant<'a>>;
type Dict = HashMap<String, OwnedVariant>;

/// niri's GNOME-compatible screen cast service.
#[proxy(
    interface = "org.gnome.Mutter.ScreenCast",
    default_service = "org.gnome.Mutter.ScreenCast",
    default_path = "/org/gnome/Mutter/ScreenCast"
)]
trait Mutter {
    fn create_session(&self, properties: Properties<'_>) -> zbus::Result<OwnedObjectPath>;
}

#[proxy(
    interface = "org.gnome.Mutter.ScreenCast.Session",
    default_service = "org.gnome.Mutter.ScreenCast"
)]
trait MutterSession {
    fn record_monitor(
        &self,
        connector: &str,
        properties: Properties<'_>,
    ) -> zbus::Result<OwnedObjectPath>;

    fn record_window(&self, properties: Properties<'_>) -> zbus::Result<OwnedObjectPath>;

    fn record_virtual(&self, properties: Properties<'_>) -> zbus::Result<OwnedObjectPath>;

    fn start(&self) -> zbus::Result<()>;

    fn stop(&self) -> zbus::Result<()>;

    #[zbus(signal)]
    fn closed(&self) -> zbus::Result<()>;
}

#[proxy(
    interface = "org.gnome.Mutter.ScreenCast.Stream",
    default_service = "org.gnome.Mutter.ScreenCast"
)]
trait MutterStream {
    #[zbus(property)]
    fn parameters(&self) -> zbus::Result<Dict>;

    #[zbus(signal)]
    fn pipe_wire_stream_added(&self, node_id: u32) -> zbus::Result<()>;
}

type DisplayMode = (String, i32, i32, f64, f64, Vec<f64>, Dict);
type DisplayId = (String, String, String, String);
type DisplayMonitor = (DisplayId, Vec<DisplayMode>, Dict);
type DisplayLogical = (i32, i32, f64, u32, bool, Vec<DisplayId>, Dict);
type DisplayState = (u32, Vec<DisplayMonitor>, Vec<DisplayLogical>, Dict);

#[proxy(
    interface = "org.gnome.Mutter.DisplayConfig",
    default_service = "org.gnome.Mutter.DisplayConfig",
    default_path = "/org/gnome/Mutter/DisplayConfig"
)]
trait DisplayConfig {
    fn get_current_state(&self) -> zbus::Result<DisplayState>;
}

#[proxy(
    interface = "org.gnome.Shell.Introspect",
    default_service = "org.gnome.Shell.Introspect",
    default_path = "/org/gnome/Shell/Introspect"
)]
trait Introspect {
    fn get_windows(&self) -> zbus::Result<HashMap<u64, Dict>>;
}

// What can be shared

/// A monitor the compositor can record.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct Monitor {
    /// What `RecordMonitor` takes.
    pub connector: String,
    /// Identity that survives a replug into another port: vendor, product and serial.
    key: String,
    name: String,
    detail: String,
}

/// A window the compositor can record.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct Toplevel {
    pub id: u64,
    /// Desktop ID without `.desktop`.
    app_id: String,
    title: String,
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

fn boolean(dict: &Dict, key: &str) -> bool {
    dict.get(key)
        .and_then(|v| bool::try_from(v.try_clone().ok()?).ok())
        .unwrap_or(false)
}

fn pair(dict: &Dict, key: &str) -> Option<(i32, i32)> {
    let value = Variant::from(dict.get(key)?.try_clone().ok()?);
    value.downcast::<(i32, i32)>().ok()
}

fn option_u32(options: &HashMap<String, OwnedVariant>, key: &str) -> Option<u32> {
    options
        .get(key)
        .and_then(|v| u32::try_from(v.try_clone().ok()?).ok())
}

/// The monitors that are on, in the compositor's order.
fn monitors((_, monitors, logical, _): DisplayState) -> Vec<Monitor> {
    let mut found = Vec::new();
    for (_, _, _, _, _, ids, _) in &logical {
        for id in ids {
            let Some((_, modes, props)) = monitors.iter().find(|(m, _, _)| m.0 == id.0) else {
                continue;
            };
            let name = string(props, "display-name")
                .filter(|n| !n.is_empty())
                .unwrap_or_else(|| id.0.clone());
            let detail = match modes.iter().find(|m| boolean(&m.6, "is-current")) {
                Some((_, w, h, ..)) => format!("{} · {w}×{h}", id.0),
                None => id.0.clone(),
            };
            found.push(Monitor {
                connector: id.0.clone(),
                key: format!("{} {} {}", id.1, id.2, id.3),
                name,
                detail,
            });
        }
    }
    found
}

/// Bidirectional isolates niri wraps around parts of window titles; they render as boxes.
fn clean_title(title: &str) -> String {
    title
        .chars()
        .filter(|c| !('\u{2066}'..='\u{2069}').contains(c))
        .collect()
}

/// The windows that can be shared, oldest first, without this backend's own dialogs.
fn windows(list: HashMap<u64, Dict>) -> Vec<Toplevel> {
    let mut found: Vec<Toplevel> = list
        .into_iter()
        .filter_map(|(id, props)| {
            let app_id = string(&props, "app-id").unwrap_or_default();
            let app_id = app_id
                .strip_suffix(".desktop")
                .unwrap_or(&app_id)
                .to_string();
            (app_id != APP_ID).then(|| Toplevel {
                id,
                app_id,
                title: clean_title(&string(&props, "title").unwrap_or_default()),
            })
        })
        .collect();
    found.sort_by_key(|w| w.id);
    found
}

/// Current monitors and windows; a service that does not answer counts as having none.
async fn inventory(connection: &Connection) -> (Vec<Monitor>, Vec<Toplevel>) {
    let displays = async {
        match DisplayConfigProxy::new(connection).await {
            Ok(proxy) => proxy.get_current_state().await.map(monitors),
            Err(e) => Err(e),
        }
        .unwrap_or_else(|e| {
            log::warn!("cannot list monitors: {e}");
            Vec::new()
        })
    };
    let toplevels = async {
        match IntrospectProxy::new(connection).await {
            Ok(proxy) => proxy.get_windows().await.map(windows),
            Err(e) => Err(e),
        }
        .unwrap_or_else(|e| {
            log::warn!("cannot list windows: {e}");
            Vec::new()
        })
    };
    join(displays, toplevels).await
}

// Persistence

/// A source as remembered between sessions.
#[derive(Clone, Debug, PartialEq)]
pub(super) enum Saved {
    Monitor { key: String },
    Window { app_id: String, title: String },
    Virtual,
}

impl Saved {
    fn of(source: &Source) -> Self {
        match source {
            Source::Monitor(m) => Saved::Monitor { key: m.key.clone() },
            Source::Window(w) => Saved::Window {
                app_id: w.app_id.clone(),
                title: w.title.clone(),
            },
            Source::Virtual => Saved::Virtual,
        }
    }
}

/// What a remembered selection holds: the devices of a remote-desktop session (none for a
/// plain screen cast), whether the user shared the clipboard, and the sources.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct Restored {
    pub devices: u32,
    pub clipboard: bool,
    pub sources: Vec<Saved>,
}

/// `a(uuss)` of (stream id, source type, first and second remembered string).
fn sources_array(sources: &[Source]) -> zbus::Result<Array<'static>> {
    let element = <(u32, u32, String, String)>::SIGNATURE;
    let mut streams = Array::new(element);
    for (id, source) in sources.iter().enumerate() {
        let (a, b) = match Saved::of(source) {
            Saved::Monitor { key } => (key, String::new()),
            Saved::Window { app_id, title } => (app_id, title),
            Saved::Virtual => (String::new(), String::new()),
        };
        let stream = Structure::from((id as u32, source.kind(), a, b));
        streams.append(Variant::Structure(stream))?;
    }
    Ok(streams)
}

/// Reads what [`sources_array`] wrote.
fn saved_sources(streams: &Array<'_>) -> Option<Vec<Saved>> {
    streams
        .iter()
        .map(|stream| {
            let Variant::Structure(stream) = stream else {
                return None;
            };
            let [_, kind, a, b] = stream.fields() else {
                return None;
            };
            let a = a.downcast_ref::<&str>().ok()?.to_string();
            let b = b.downcast_ref::<&str>().ok()?.to_string();
            match kind.downcast_ref::<u32>().ok()? {
                MONITOR => Some(Saved::Monitor { key: a }),
                WINDOW => Some(Saved::Window {
                    app_id: a,
                    title: b,
                }),
                VIRTUAL => Some(Saved::Virtual),
                _ => None,
            }
        })
        .collect()
}

/// `restore_data` as `(suv)`: provider, layout version, and the payload: `a(uuss)` of the
/// sources for a screen cast, `(ua(uuss)b)` of the device types, the sources and whether the
/// clipboard was shared for a remote-desktop session (`devices` other than 0). The `b` is
/// missing from what earlier versions wrote, which reads as not shared.
pub(super) fn encode_restore(
    devices: u32,
    clipboard: bool,
    sources: &[Source],
) -> zbus::Result<OwnedVariant> {
    let streams = Variant::Array(sources_array(sources)?);
    let payload = if devices == 0 {
        streams
    } else {
        Variant::Structure(
            Structure::builder()
                .add_field(devices)
                .append_field(streams)
                .add_field(clipboard)
                .build()?,
        )
    };
    let data = Structure::builder()
        .add_field(RESTORE_PROVIDER.to_string())
        .add_field(RESTORE_VERSION)
        .append_field(Variant::Variant(Box::new(payload)))
        .build()?;
    Variant::Structure(data).try_into()
}

/// Reads what [`encode_restore`] wrote; `None` for other providers, versions or shapes.
pub(super) fn decode_restore(data: &OwnedVariant) -> Option<Restored> {
    let Variant::Structure(data) = Variant::from(data.try_clone().ok()?) else {
        return None;
    };
    let [provider, version, payload] = data.fields() else {
        return None;
    };
    if provider.downcast_ref::<&str>().ok()? != RESTORE_PROVIDER
        || version.downcast_ref::<u32>().ok()? != RESTORE_VERSION
    {
        return None;
    }
    let Variant::Variant(payload) = payload else {
        return None;
    };
    match &**payload {
        Variant::Array(streams) => Some(Restored {
            devices: 0,
            clipboard: false,
            sources: saved_sources(streams)?,
        }),
        Variant::Structure(remote) => {
            let (devices, streams, clipboard) = match remote.fields() {
                [devices, Variant::Array(streams)] => (devices, streams, false),
                [devices, Variant::Array(streams), clipboard] => {
                    (devices, streams, clipboard.downcast_ref::<bool>().ok()?)
                }
                _ => return None,
            };
            Some(Restored {
                devices: devices.downcast_ref::<u32>().ok()?,
                clipboard,
                sources: saved_sources(streams)?,
            })
        }
        _ => None,
    }
}

/// Number of edits that turn `a` into `b`.
fn distance(a: &str, b: &str) -> usize {
    let b: Vec<char> = b.chars().collect();
    let mut row: Vec<usize> = (0..=b.len()).collect();
    for (i, ca) in a.chars().enumerate() {
        let mut diagonal = row[0];
        row[0] = i + 1;
        for (j, cb) in b.iter().enumerate() {
            let up = row[j + 1];
            row[j + 1] = (diagonal + usize::from(ca != *cb))
                .min(row[j] + 1)
                .min(up + 1);
            diagonal = up;
        }
    }
    row[b.len()]
}

/// The open window that stands for a remembered one: same app, and the closest title.
/// Titles change all the time (tabs, documents), so a title that moved far still counts
/// when it is the app's only window.
fn find_window<'a>(
    app_id: &str,
    title: &str,
    windows: &'a [Toplevel],
    taken: &[u64],
) -> Option<&'a Toplevel> {
    let candidates: Vec<&Toplevel> = windows
        .iter()
        .filter(|w| w.app_id == app_id && !taken.contains(&w.id))
        .collect();
    let best = candidates
        .iter()
        .min_by_key(|w| distance(&w.title, title))
        .copied()?;
    let close = distance(&best.title, title) <= title.chars().count() / 2;
    (close || candidates.len() == 1).then_some(best)
}

/// The sources a remembered selection stands for now; `None` when any is gone, or the
/// request no longer allows it, so the user is asked again.
fn resolve(
    saved: &[Saved],
    select: &Selection,
    monitors: &[Monitor],
    windows: &[Toplevel],
) -> Option<Vec<Source>> {
    if saved.is_empty() || (!select.multiple && saved.len() > 1) {
        return None;
    }
    let mut sources = Vec::new();
    let mut taken = Vec::new();
    for item in saved {
        let source = match item {
            Saved::Monitor { key } if select.types & MONITOR != 0 => {
                Source::Monitor(monitors.iter().find(|m| &m.key == key)?.clone())
            }
            Saved::Window { app_id, title } if select.types & WINDOW != 0 => {
                let window = find_window(app_id, title, windows, &taken)?;
                taken.push(window.id);
                Source::Window(window.clone())
            }
            Saved::Virtual if select.types & VIRTUAL != 0 => Source::Virtual,
            _ => return None,
        };
        sources.push(source);
    }
    Some(sources)
}

/// The sources a remembered selection stands for now, for a request of `devices` and, when
/// it asked for sources, `select`; `None` when the user has to be asked again. Remembered
/// devices must cover the ones requested: permissions the user has since withdrawn (or never
/// gave to this app) are not granted behind their back.
pub(super) fn restore(
    saved: &Restored,
    devices: u32,
    select: Option<&Selection>,
    monitors: &[Monitor],
    windows: &[Toplevel],
) -> Option<Vec<Source>> {
    if devices & !saved.devices != 0 {
        return None;
    }
    match select {
        None => Some(Vec::new()),
        Some(select) => resolve(&saved.sources, select, monitors, windows),
    }
}

// Sessions

/// What `SelectSources` asked for.
#[derive(Clone, Copy, Debug)]
pub(super) struct Selection {
    pub types: u32,
    pub multiple: bool,
    pub cursor_mode: u32,
}

/// A running compositor session.
pub(super) struct Cast {
    session: MutterSessionProxy<'static>,
    /// Dropping it tells the watcher thread to stop listening.
    _watch: oneshot::Sender<()>,
}

pub(super) struct State {
    /// `None` until `SelectSources`.
    pub select: Option<Selection>,
    pub persist_mode: u32,
    pub restore: Option<Restored>,
    cast: Option<Cast>,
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
pub(super) type Sessions = Arc<Mutex<HashMap<OwnedObjectPath, State>>>;

/// Locks the registry; a panic elsewhere does not make it unusable.
pub(super) fn lock(sessions: &Sessions) -> MutexGuard<'_, HashMap<OwnedObjectPath, State>> {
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

/// Stops the compositor session of a closed portal session.
async fn stop(cast: Cast) {
    let Cast { session, _watch } = cast;
    drop(_watch);
    if let Err(e) = session.stop().await {
        log::debug!(
            "compositor session {} already stopped: {e}",
            session.inner().path()
        );
    }
}

/// Exports a new session object at `session_handle` and registers `state` for it. `false`
/// when it could not be made, after logging why.
pub(super) async fn open_session(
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

/// The compositor ended the session by itself (a window closed, niri quit its cast): tell
/// the frontend and forget it.
async fn closed_by_compositor(
    connection: &Connection,
    sessions: &Sessions,
    handle: &OwnedObjectPath,
) {
    let Some(state) = lock(sessions).remove(handle) else {
        return;
    };
    // The compositor already ended the cast; what is left to release is the input devices.
    drop(dispose(state).await);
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

/// Listens on a thread of its own for the compositor closing the session, until the
/// session is closed from this side (`stop` is dropped).
fn watch(
    connection: Connection,
    handle: OwnedObjectPath,
    sessions: Sessions,
    mut closed: ClosedStream,
    stop: oneshot::Receiver<()>,
) {
    std::thread::spawn(move || {
        block_on(async move {
            if let Either::Left((Some(_), _)) = select(closed.next(), stop).await {
                closed_by_compositor(&connection, &sessions, &handle).await;
            }
        });
    });
}

/// Stops a compositor session that was started for a request that went away.
struct Guard(Option<MutterSessionProxy<'static>>);

impl Guard {
    fn disarm(mut self) -> MutterSessionProxy<'static> {
        self.0.take().expect("a guard is disarmed once")
    }
}

impl Drop for Guard {
    fn drop(&mut self) {
        if let Some(session) = self.0.take() {
            std::thread::spawn(move || {
                if let Err(e) = block_on(session.stop()) {
                    log::debug!("cannot stop the compositor session: {e}");
                }
            });
        }
    }
}

/// How `Mutter` numbers the cursor modes: hidden, embedded, metadata.
fn compositor_cursor_mode(mode: u32) -> u32 {
    match mode {
        2 => 1,
        4 => 2,
        _ => 0,
    }
}

/// One stream of a started cast.
pub(super) struct Stream {
    pub node: u32,
    pub source: Source,
    /// The monitor's size in the compositor's coordinate space; what a remote-desktop client
    /// addresses absolute positions in.
    pub size: Option<(i32, i32)>,
    props: HashMap<String, OwnedVariant>,
}

impl Stream {
    /// What the compositor calls this stream, for pairing it with a remote-desktop region.
    pub fn mapping_id(&self) -> Option<String> {
        String::try_from(self.props.get("mapping_id")?.try_clone().ok()?).ok()
    }
}

pub(super) fn variant<'a>(value: impl Into<Variant<'a>>) -> OwnedVariant {
    OwnedVariant::try_from(value.into()).expect("a value without file descriptors")
}

/// How often `pw-dump` is asked for a node the compositor has just announced, and how long
/// to wait in between: the node can take a moment to reach the registry.
const SERIAL_ATTEMPTS: u32 = 20;
const SERIAL_RETRY: Duration = Duration::from_millis(50);

/// The `object.serial` of PipeWire node `node` in `pw-dump`'s JSON.
fn serial_in_dump(dump: &str, node: u32) -> Option<u64> {
    let objects: serde_json::Value = serde_json::from_str(dump).ok()?;
    let object = objects
        .as_array()?
        .iter()
        .find(|o| o["id"] == node && o["type"] == "PipeWire:Interface:Node")?;
    let serial = &object["info"]["props"]["object.serial"];
    serial.as_u64().or_else(|| serial.as_str()?.parse().ok())
}

/// The PipeWire serial of `node`, which unlike the node id is never reused. There is no
/// libpipewire to ask, so `pw-dump` does; `None` (logged) when it cannot be found.
fn pipewire_serial(node: u32) -> Option<u64> {
    for attempt in 0..SERIAL_ATTEMPTS {
        if attempt > 0 {
            std::thread::sleep(SERIAL_RETRY);
        }
        match std::process::Command::new("pw-dump")
            .arg(node.to_string())
            .stdin(std::process::Stdio::null())
            .output()
        {
            Ok(output) if output.status.success() => {
                let dump = String::from_utf8_lossy(&output.stdout);
                if let Some(serial) = serial_in_dump(&dump, node) {
                    return Some(serial);
                }
            }
            Ok(output) => log::debug!("pw-dump {node} failed: {}", output.status),
            Err(e) => {
                log::warn!("cannot run pw-dump, so streams carry no pipewire-serial: {e}");
                return None;
            }
        }
    }
    log::warn!("PipeWire node {node} is not listed by pw-dump: its stream has no pipewire-serial");
    None
}

/// Records `sources` in a new compositor session, starts it, and waits for every PipeWire
/// node. The session is stopped again on any failure.
async fn start_cast(
    connection: &Connection,
    sources: &[Source],
    cursor_mode: u32,
) -> zbus::Result<(MutterSessionProxy<'static>, ClosedStream, Vec<Stream>)> {
    let path = MutterProxy::new(connection)
        .await?
        .create_session(Properties::new())
        .await?;
    let session = MutterSessionProxy::builder(connection)
        .path(path)
        .build()
        .await?;
    let guard = Guard(Some(session.clone()));
    let closed = session.receive_closed().await?;

    let mut pending = Vec::new();
    for (id, source) in sources.iter().enumerate() {
        let mut props = Properties::new();
        props.insert(
            "cursor-mode",
            Variant::U32(compositor_cursor_mode(cursor_mode)),
        );
        let path = match source {
            Source::Monitor(m) => session.record_monitor(&m.connector, props).await?,
            Source::Window(w) => {
                props.insert("window-id", Variant::U64(w.id));
                session.record_window(props).await?
            }
            Source::Virtual => session.record_virtual(props).await?,
        };
        let stream = MutterStreamProxy::builder(connection)
            .path(path)
            .build()
            .await?;
        // Subscribed before `Start`, which is when the node ids are published.
        let added = stream.receive_pipe_wire_stream_added().await?;
        pending.push((id, source.clone(), stream, added));
    }
    session.start().await?;

    let mut deadline = pin!(sleep(STREAM_TIMEOUT));
    let mut streams = Vec::new();
    for (id, source, stream, mut added) in pending {
        let node = match select(pin!(added.next()), &mut deadline).await {
            Either::Left((Some(signal), _)) => signal.args()?.node_id,
            _ => {
                return Err(zbus::Error::Failure(
                    "the compositor published no stream".into(),
                ));
            }
        };
        let params = stream.parameters().await.unwrap_or_default();
        let kind = source.kind();
        let mut props = HashMap::new();
        props.insert("id".to_string(), variant(id.to_string()));
        props.insert("source_type".to_string(), variant(kind));
        // The portal defines a position for monitors only, and niri never learns a window's
        // size (it reports 1×1), so a window gets neither.
        let size = pair(&params, "size").filter(|_| kind != WINDOW);
        if kind != WINDOW {
            if let Some(position) = pair(&params, "position") {
                props.insert("position".to_string(), variant(Structure::from(position)));
            }
            if let Some(size) = size {
                props.insert("size".to_string(), variant(Structure::from(size)));
            }
        }
        if let Some(mapping) = string(&params, "mapping-id") {
            props.insert("mapping_id".to_string(), variant(mapping));
        }
        if let Some(serial) = unblock(move || pipewire_serial(node)).await {
            props.insert("pipewire-serial".to_string(), variant(serial));
        }
        streams.push(Stream {
            node,
            source,
            size,
            props,
        });
    }
    Ok((guard.disarm(), closed, streams))
}

/// Starts a compositor cast of `sources` for the session `session_handle` and keeps it with
/// the session, so closing either ends both. `None` (logged) when it cannot be started or the
/// session went away meanwhile.
pub(super) async fn start_sources(
    connection: &Connection,
    sessions: &Sessions,
    session_handle: &OwnedObjectPath,
    sources: &[Source],
    cursor_mode: u32,
) -> Option<Vec<Stream>> {
    let (session, closed, streams) = match start_cast(connection, sources, cursor_mode).await {
        Ok(started) => started,
        Err(e) => {
            log::warn!("cannot start the screen cast: {e}");
            return None;
        }
    };
    let guard = Guard(Some(session));
    let (watch_tx, watch_rx) = oneshot::channel();
    {
        let mut locked = lock(sessions);
        let Some(state) = locked.get_mut(session_handle) else {
            log::warn!("session {session_handle} closed while starting");
            return None;
        };
        state.cast = Some(Cast {
            session: guard.disarm(),
            _watch: watch_tx,
        });
    }
    watch(
        connection.clone(),
        session_handle.clone(),
        sessions.clone(),
        closed,
        watch_rx,
    );
    Some(streams)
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

/// Source types the compositor supports: monitors and windows always, virtual monitors
/// when its session object has `RecordVirtual`. Asked once, over a connection of its own
/// so the answer cannot wait on this service's own executor.
async fn available_source_types() -> u32 {
    static TYPES: OnceLock<u32> = OnceLock::new();
    async fn probe() -> zbus::Result<u32> {
        let connection = Connection::session().await?;
        let path = MutterProxy::new(&connection)
            .await?
            .create_session(Properties::new())
            .await?;
        let session = MutterSessionProxy::builder(&connection)
            .path(&path)
            .build()
            .await?;
        let xml = zbus::fdo::IntrospectableProxy::builder(&connection)
            .destination("org.gnome.Mutter.ScreenCast")
            .path(&path)
            .build()
            .await?
            .introspect()
            .await;
        if let Err(e) = session.stop().await {
            log::debug!("probe session already stopped: {e}");
        }
        let virtual_monitors = xml?.contains("RecordVirtual");
        Ok(MONITOR | WINDOW | if virtual_monitors { VIRTUAL } else { 0 })
    }
    if let Some(types) = TYPES.get() {
        return *types;
    }
    match probe().await {
        Ok(types) => *TYPES.get_or_init(|| types),
        Err(e) => {
            log::warn!("cannot ask the compositor which sources it records: {e}");
            MONITOR | WINDOW
        }
    }
}

// Asking

/// What starting a session needs from the user, or from what they remembered.
pub(super) struct Ask {
    pub app_id: String,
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
/// otherwise. `None` when the user cancelled.
pub(super) async fn decide(ui: &Ui, connection: &Connection, ask: Ask) -> Option<Answer> {
    let (monitors, windows) = match ask.select {
        Some(_) => inventory(connection).await,
        None => (Vec::new(), Vec::new()),
    };
    // The clipboard is as much a permission as the devices: what was remembered must have
    // included it.
    if let Some(saved) = &ask.restore
        && (saved.clipboard || !ask.clipboard)
        && let Some(sources) = restore(saved, ask.devices, ask.select.as_ref(), &monitors, &windows)
    {
        return Some(Answer {
            sources,
            devices: ask.devices,
            clipboard: ask.clipboard,
            persist_mode: ask.persist_mode,
        });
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
    let Pick {
        sources,
        devices,
        clipboard,
        remember,
    } = dialog::show(ui, options, move |reply, window, cx| {
        Picker::new(spec, reply, window, cx)
    })
    .await?;
    Some(Answer {
        sources,
        devices,
        clipboard,
        persist_mode: if remember { ask.persist_mode } else { 0 },
    })
}

// The interface

pub struct Portal {
    ui: Ui,
    sessions: Sessions,
}

impl Portal {
    pub fn new(ui: Ui) -> Self {
        ui.run(|cx| {
            cx.bind_keys([
                KeyBinding::new("up", SelectPrevious, Some(BINDINGS)),
                KeyBinding::new("down", SelectNext, Some(BINDINGS)),
                KeyBinding::new("space", Toggle, Some(BINDINGS)),
            ])
        });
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
    let types = option_u32(options, "types").unwrap_or(MONITOR);
    let types = types & available_source_types().await;
    let cursor_mode = option_u32(options, "cursor_mode").unwrap_or(CURSOR_HIDDEN);
    if types == 0 || !matches!(cursor_mode, 1 | 2 | 4) {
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
        available_source_types().await
    }

    #[zbus(property)]
    fn available_cursor_modes(&self) -> u32 {
        CURSOR_MODES
    }

    #[zbus(out_args("response", "results"))]
    async fn create_session(
        &self,
        #[zbus(connection)] connection: &Connection,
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
                session_handle,
                State::new(None),
            )
            .await
            {
                return request::failed();
            }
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
        _parent_window: String,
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
                select: Some(select),
                devices: 0,
                clipboard: false,
                persist_mode,
                restore,
            };
            let Some(Answer {
                sources,
                persist_mode,
                ..
            }) = decide(&ui, &connection, ask).await
            else {
                return request::cancelled();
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

// The dialog

/// One row of the picker.
#[derive(Clone)]
struct Item {
    source: Source,
    title: String,
    detail: Option<String>,
    /// The app's icon, for windows.
    icon: Option<PathBuf>,
    /// The app's name, for the placeholder icon.
    app_name: String,
}

/// The rows to offer: monitors, then a virtual monitor, then windows.
fn items(monitors: &[Monitor], windows: &[Toplevel], types: u32) -> Vec<Item> {
    let mut items = Vec::new();
    if types & MONITOR != 0 {
        items.extend(monitors.iter().map(|m| Item {
            source: Source::Monitor(m.clone()),
            title: m.name.clone(),
            detail: Some(m.detail.clone()),
            icon: None,
            app_name: String::new(),
        }));
    }
    if types & VIRTUAL != 0 {
        items.push(Item {
            source: Source::Virtual,
            title: rust_i18n::t!("screencast.virtual_title").into_owned(),
            detail: Some(rust_i18n::t!("screencast.virtual_detail").into_owned()),
            icon: None,
            app_name: String::new(),
        });
    }
    if types & WINDOW != 0 {
        items.extend(windows.iter().map(|w| {
            let app = desktop::app_info(&w.app_id);
            Item {
                source: Source::Window(w.clone()),
                title: if w.title.is_empty() {
                    app.name.clone()
                } else {
                    w.title.clone()
                },
                detail: Some(app.name.clone()),
                icon: app.icon,
                app_name: app.name,
            }
        }));
    }
    items
}

struct Spec {
    items: Vec<Item>,
    /// Source types the app may pick from; 0 when it wants none.
    types: u32,
    multiple: bool,
    /// Device types the app wants to control; 0 for a plain screen cast.
    devices: u32,
    /// Whether to ask about sharing the clipboard.
    clipboard: bool,
    can_remember: bool,
    requester: Option<String>,
}

struct Pick {
    sources: Vec<Source>,
    /// The device types the user left allowed.
    devices: u32,
    clipboard: bool,
    remember: bool,
}

/// The device types a remote-desktop dialog can ask about, with their labels.
const DEVICE_ROWS: [(u32, &str, &str); 2] = [
    (
        KEYBOARD,
        "remote_desktop.keyboard",
        "remote_desktop.keyboard_detail",
    ),
    (
        POINTER,
        "remote_desktop.pointer",
        "remote_desktop.pointer_detail",
    ),
];

/// A row of the remote-desktop dialog: a checkbox for something the app may be allowed,
/// with a line on what it lets the app do. `index` tells the rows apart.
fn consent_row(index: usize, allowed: bool, label: &str, detail: &str, t: &Theme) -> Stateful<Div> {
    div()
        .id(("device", index))
        .flex()
        .items_center()
        .gap_2()
        .cursor_pointer()
        .child(widgets::checkbox(("device-box", index), allowed, t))
        .child(
            // Bounded so a long detail (the clipboard's, in Italian) wraps inside the dialog.
            div()
                .flex_1()
                .min_w_0()
                .flex()
                .flex_col()
                .child(
                    div()
                        .text_sm()
                        .text_color(t.fg)
                        .child(rust_i18n::t!(label).into_owned()),
                )
                .child(
                    div()
                        .map(widgets::small)
                        .text_color(t.muted)
                        .child(rust_i18n::t!(detail).into_owned()),
                ),
        )
}

#[derive(Clone, Copy, PartialEq)]
enum Tab {
    Screens,
    Windows,
}

impl Tab {
    fn of(source: &Source) -> Tab {
        match source {
            Source::Window(_) => Tab::Windows,
            _ => Tab::Screens,
        }
    }

    fn label(self) -> String {
        match self {
            Tab::Screens => rust_i18n::t!("screencast.screens"),
            Tab::Windows => rust_i18n::t!("screencast.windows"),
        }
        .into_owned()
    }

    fn id(self) -> &'static str {
        match self {
            Tab::Screens => "tab-screens",
            Tab::Windows => "tab-windows",
        }
    }
}

struct Picker {
    focus: FocusHandle,
    items: Vec<Item>,
    tabs: Vec<Tab>,
    tab: Tab,
    multiple: bool,
    /// Whether sources are being asked about, or only device permission.
    sources: bool,
    /// The device types asked for, and whether each is still allowed.
    devices: Vec<(u32, bool)>,
    /// Whether the clipboard is asked about, and if so whether it is still allowed.
    clipboard: Option<bool>,
    can_remember: bool,
    remember: bool,
    requester: Option<String>,
    /// Indices into `items`, in the order they were picked.
    selected: Vec<usize>,
    /// Item the keyboard is on.
    cursor: Option<usize>,
    scroll: ScrollHandle,
    reply: Reply<Pick>,
}

impl Picker {
    fn new(spec: Spec, reply: Reply<Pick>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let focus = cx.focus_handle();
        window.focus(&focus, cx);
        let mut tabs = Vec::new();
        if spec.types & (MONITOR | VIRTUAL) != 0 {
            tabs.push(Tab::Screens);
        }
        if spec.types & WINDOW != 0 {
            tabs.push(Tab::Windows);
        }
        let tab = tabs.first().copied().unwrap_or(Tab::Screens);
        Self {
            focus,
            items: spec.items,
            tabs,
            tab,
            multiple: spec.multiple,
            sources: spec.types != 0,
            devices: DEVICE_ROWS
                .iter()
                .filter(|(device, ..)| spec.devices & device != 0)
                .map(|(device, ..)| (*device, true))
                .collect(),
            clipboard: spec.clipboard.then_some(true),
            can_remember: spec.can_remember,
            remember: true,
            requester: spec.requester,
            selected: Vec::new(),
            cursor: None,
            scroll: ScrollHandle::new(),
            reply,
        }
    }

    /// Items of the current tab.
    fn visible(&self) -> Vec<usize> {
        (0..self.items.len())
            .filter(|&i| Tab::of(&self.items[i].source) == self.tab)
            .collect()
    }

    fn set_tab(&mut self, tab: Tab, cx: &mut Context<Self>) {
        if tab == self.tab {
            return;
        }
        self.tab = tab;
        self.cursor = None;
        if !self.multiple {
            self.selected.clear();
        }
        cx.notify();
    }

    fn toggle(&mut self, index: usize) {
        self.cursor = Some(index);
        match self.selected.iter().position(|&i| i == index) {
            Some(at) if self.multiple => {
                self.selected.remove(at);
            }
            Some(_) => {}
            None if self.multiple => self.selected.push(index),
            None => self.selected = vec![index],
        }
    }

    fn step(&mut self, delta: isize, cx: &mut Context<Self>) {
        let visible = self.visible();
        if visible.is_empty() {
            return;
        }
        let current = self
            .cursor
            .and_then(|c| visible.iter().position(|&i| i == c));
        let next = match current {
            Some(at) => (at as isize + delta).clamp(0, visible.len() as isize - 1) as usize,
            None => 0,
        };
        self.cursor = Some(visible[next]);
        if !self.multiple {
            self.selected = vec![visible[next]];
        }
        self.scroll.scroll_to_item(next);
        cx.notify();
    }

    /// Something is chosen for every part the dialog asks about: a source, if it asks for
    /// one, and at least one device, if it asks for any.
    fn can_confirm(&self) -> bool {
        (!self.sources || !self.selected.is_empty())
            && (self.devices.is_empty() || self.devices.iter().any(|(_, allowed)| *allowed))
    }

    fn confirm(&mut self, window: &mut Window) {
        if !self.can_confirm() {
            return;
        }
        let sources = self
            .selected
            .iter()
            .map(|&i| self.items[i].source.clone())
            .collect();
        let devices = self
            .devices
            .iter()
            .filter(|(_, allowed)| *allowed)
            .fold(0, |mask, (device, _)| mask | device);
        let remember = self.can_remember && self.remember;
        self.reply.send(
            Pick {
                sources,
                devices,
                clipboard: self.clipboard.unwrap_or(false),
                remember,
            },
            window,
        );
    }

    fn subtitle(&self, types: u32) -> SharedString {
        if !self.devices.is_empty() {
            return match (self.requester.as_deref(), self.sources) {
                (Some(app), true) => rust_i18n::t!("remote_desktop.subtitle_app_screen", app = app),
                (Some(app), false) => rust_i18n::t!("remote_desktop.subtitle_app", app = app),
                (None, true) => rust_i18n::t!("remote_desktop.subtitle_screen"),
                (None, false) => rust_i18n::t!("remote_desktop.subtitle"),
            }
            .into_owned()
            .into();
        }
        let screen = types & (MONITOR | VIRTUAL) != 0;
        let window = types & WINDOW != 0;
        match (self.requester.as_deref(), screen, window) {
            (Some(app), true, true) => rust_i18n::t!("screencast.subtitle_app_both", app = app),
            (Some(app), false, true) => rust_i18n::t!("screencast.subtitle_app_window", app = app),
            (Some(app), _, _) => rust_i18n::t!("screencast.subtitle_app_screen", app = app),
            (None, true, true) => rust_i18n::t!("screencast.subtitle_both"),
            (None, false, true) => rust_i18n::t!("screencast.subtitle_window"),
            (None, _, _) => rust_i18n::t!("screencast.subtitle_screen"),
        }
        .into_owned()
        .into()
    }
}

impl Render for Picker {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = Theme::get(cx);
        let visible = self.visible();
        let types = self
            .items
            .iter()
            .fold(0, |types, item| types | item.source.kind());
        let can_share = self.can_confirm();
        let controls = !self.devices.is_empty();

        let clipboard = self.clipboard.map(|allowed| {
            consent_row(
                self.devices.len(),
                allowed,
                "remote_desktop.clipboard",
                "remote_desktop.clipboard_detail",
                &t,
            )
            .on_click(cx.listener(|this, _, _, cx| {
                this.clipboard = this.clipboard.map(|allowed| !allowed);
                cx.notify();
            }))
        });
        let devices = div()
            .flex()
            .flex_col()
            .flex_none()
            .gap_2()
            .children(
                self.devices
                    .iter()
                    .enumerate()
                    .map(|(index, (device, allowed))| {
                        let &(_, label, detail) = DEVICE_ROWS
                            .iter()
                            .find(|(kind, ..)| kind == device)
                            .expect("every device has a row");
                        consent_row(index, *allowed, label, detail, &t).on_click(cx.listener(
                            move |this, _, _, cx| {
                                this.devices[index].1 = !this.devices[index].1;
                                cx.notify();
                            },
                        ))
                    }),
            )
            .children(clipboard);

        let tabs = div()
            .flex()
            .flex_none()
            .gap_1()
            .p_1()
            .rounded_md()
            .bg(t.surface)
            .border_1()
            .border_color(t.border)
            .children(self.tabs.iter().map(|&tab| {
                let active = tab == self.tab;
                div()
                    .id(tab.id())
                    .flex_1()
                    .flex()
                    .justify_center()
                    .py_1()
                    .rounded(px(6.0))
                    .text_sm()
                    .cursor_pointer()
                    .when(active, |d| d.bg(t.selection_bg).text_color(t.selection_fg))
                    .when(!active, |d| d.text_color(t.muted))
                    .child(tab.label())
                    .on_click(cx.listener(move |this, _, _, cx| this.set_tab(tab, cx)))
            }));

        let rows = div()
            .id("sources")
            .flex()
            .flex_col()
            .gap_1()
            .px_1()
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .track_scroll(&self.scroll)
            .children(visible.iter().map(|&index| {
                let item = &self.items[index];
                let selected = self.selected.contains(&index);
                let mut row = widgets::row(("source", index), selected, &t)
                    .border_1()
                    .border_color(gpui::transparent_black());
                if !selected && self.cursor == Some(index) {
                    row = row.border_color(t.muted);
                }
                let icon = match &item.source {
                    Source::Monitor(_) => {
                        widgets::icon("screencast-monitor", 24.0, widgets::row_fg(selected, &t))
                            .into_any_element()
                    }
                    Source::Virtual => {
                        widgets::icon("screencast-virtual", 24.0, widgets::row_fg(selected, &t))
                            .into_any_element()
                    }
                    Source::Window(_) => {
                        widgets::app_icon(item.icon.clone(), &item.app_name, 32.0, &t)
                    }
                };
                row.when(self.multiple, |row| {
                    row.child(widgets::checkbox(("pick", index), selected, &t))
                })
                .child(icon)
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .min_w_0()
                        .child(
                            div()
                                .text_sm()
                                .text_color(widgets::row_fg(selected, &t))
                                .truncate()
                                .child(item.title.clone()),
                        )
                        .children(item.detail.clone().map(|d| {
                            div()
                                .map(widgets::small)
                                .text_color(widgets::row_muted(selected, &t))
                                .truncate()
                                .child(d)
                        })),
                )
                .on_click(cx.listener(
                    move |this, event: &gpui::ClickEvent, window, cx| {
                        this.toggle(index);
                        if !this.multiple && event.click_count() >= 2 {
                            this.confirm(window);
                        }
                        cx.notify();
                    },
                ))
            }))
            .when(visible.is_empty(), |list| {
                list.child(
                    div()
                        .flex()
                        .flex_1()
                        .items_center()
                        .justify_center()
                        .child(widgets::note(
                            match self.tab {
                                Tab::Screens => rust_i18n::t!("screencast.no_screen"),
                                Tab::Windows => rust_i18n::t!("screencast.no_window"),
                            }
                            .into_owned(),
                            &t,
                        )),
                )
            });
        let list = widgets::list_box(&t)
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .child(rows);

        let remember = div()
            .id("remember")
            .flex()
            .items_center()
            .gap_2()
            .cursor_pointer()
            .child(widgets::checkbox("remember-box", self.remember, &t))
            .child(
                div().text_sm().text_color(t.fg_2).child(
                    if controls {
                        rust_i18n::t!("remote_desktop.remember")
                    } else {
                        rust_i18n::t!("screencast.remember")
                    }
                    .into_owned(),
                ),
            )
            .on_click(cx.listener(|this, _, _, cx| {
                this.remember = !this.remember;
                cx.notify();
            }));

        dialog::root(&self.focus, &t)
            .key_context(KEY_CONTEXT)
            .on_action(cx.listener(|this, _: &Cancel, window, _| this.reply.cancel(window)))
            .on_action(cx.listener(|this, _: &Confirm, window, _| this.confirm(window)))
            .on_action(cx.listener(|this, _: &SelectPrevious, _, cx| this.step(-1, cx)))
            .on_action(cx.listener(|this, _: &SelectNext, _, cx| this.step(1, cx)))
            .on_action(cx.listener(|this, _: &Toggle, _, cx| {
                if this.multiple
                    && let Some(index) = this.cursor
                {
                    this.toggle(index);
                    cx.notify();
                }
            }))
            .child(dialog::header(
                Some(widgets::icon("screencast-monitor", 28.0, t.accent).into_any_element()),
                if controls {
                    rust_i18n::t!("remote_desktop.title")
                } else {
                    rust_i18n::t!("screencast.title")
                }
                .into_owned(),
                Some(self.subtitle(types)),
                &t,
            ))
            .child(
                dialog::body()
                    .when(controls, |body| body.child(devices))
                    .when(self.sources, |body| {
                        body.when(self.tabs.len() > 1, |body| body.child(tabs))
                            .child(list)
                    }),
            )
            .child(
                dialog::footer(&t)
                    .when(self.can_remember, |f| {
                        f.child(div().flex_1().child(remember))
                    })
                    .child(
                        widgets::button(
                            "cancel",
                            rust_i18n::t!("common.cancel").into_owned(),
                            Kind::Secondary,
                            false,
                            &t,
                        )
                        .on_click(cx.listener(|this, _, window, _| this.reply.cancel(window))),
                    )
                    .child(
                        widgets::button(
                            "share",
                            if controls {
                                rust_i18n::t!("remote_desktop.allow")
                            } else {
                                rust_i18n::t!("screencast.share")
                            }
                            .into_owned(),
                            Kind::Primary,
                            !can_share,
                            &t,
                        )
                        .when(can_share, |b| {
                            b.on_click(cx.listener(|this, _, window, _| this.confirm(window)))
                        }),
                    ),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn monitor(connector: &str, key: &str) -> Monitor {
        Monitor {
            connector: connector.into(),
            key: key.into(),
            name: connector.into(),
            detail: connector.into(),
        }
    }

    fn window(id: u64, app_id: &str, title: &str) -> Toplevel {
        Toplevel {
            id,
            app_id: app_id.into(),
            title: title.into(),
        }
    }

    fn selection(types: u32, multiple: bool) -> Selection {
        Selection {
            types,
            multiple,
            cursor_mode: CURSOR_HIDDEN,
        }
    }

    #[test]
    fn restore_data_survives_encoding() {
        let sources = vec![
            Source::Monitor(monitor("eDP-1", "BOE 0x0A85 eDP-1")),
            Source::Window(window(7, "org.mozilla.firefox", "Inbox — Mozilla Firefox")),
            Source::Virtual,
        ];
        let data = encode_restore(0, false, &sources).expect("encodes");
        assert_eq!(
            decode_restore(&data),
            Some(Restored {
                devices: 0,
                clipboard: false,
                sources: saved_sources_of(&sources),
            })
        );
    }

    fn saved_sources_of(sources: &[Source]) -> Vec<Saved> {
        sources.iter().map(Saved::of).collect()
    }

    #[test]
    fn remote_desktop_restore_data_keeps_the_devices() {
        let sources = vec![
            Source::Monitor(monitor("DP-2", "DEL 0x1234 SN1")),
            Source::Window(window(3, "term", "work")),
        ];
        let data = encode_restore(KEYBOARD | POINTER, true, &sources).expect("encodes");
        assert_eq!(
            decode_restore(&data),
            Some(Restored {
                devices: KEYBOARD | POINTER,
                clipboard: true,
                sources: vec![
                    Saved::Monitor {
                        key: "DEL 0x1234 SN1".into()
                    },
                    Saved::Window {
                        app_id: "term".into(),
                        title: "work".into()
                    },
                ],
            })
        );
        // Without sources: a session that only injects input.
        let data = encode_restore(POINTER, false, &[]).expect("encodes");
        assert_eq!(
            decode_restore(&data),
            Some(Restored {
                devices: POINTER,
                clipboard: false,
                sources: Vec::new(),
            })
        );
    }

    #[test]
    fn restore_data_from_before_the_clipboard_reads_as_not_shared() {
        let old: OwnedVariant = Variant::Structure(
            Structure::builder()
                .add_field(RESTORE_PROVIDER.to_string())
                .add_field(RESTORE_VERSION)
                .append_field(Variant::Variant(Box::new(Variant::Structure(
                    Structure::builder()
                        .add_field(POINTER)
                        .append_field(Variant::Array(sources_array(&[]).expect("an array")))
                        .build()
                        .expect("a structure"),
                ))))
                .build()
                .expect("a structure"),
        )
        .try_into()
        .expect("owned");
        assert_eq!(
            decode_restore(&old),
            Some(Restored {
                devices: POINTER,
                clipboard: false,
                sources: Vec::new(),
            })
        );
    }

    #[test]
    fn remembered_devices_must_cover_the_ones_requested() {
        let monitors = [monitor("eDP-1", "k")];
        let saved = Restored {
            devices: POINTER,
            clipboard: false,
            sources: vec![Saved::Monitor { key: "k".into() }],
        };
        let select = selection(MONITOR, false);
        assert_eq!(
            restore(&saved, POINTER, Some(&select), &monitors, &[]),
            Some(vec![Source::Monitor(monitors[0].clone())])
        );
        // The app now also wants the keyboard: ask again.
        assert_eq!(
            restore(&saved, KEYBOARD | POINTER, Some(&select), &monitors, &[]),
            None
        );
        // Asking for less than was granted is fine.
        let both = Restored {
            devices: KEYBOARD | POINTER,
            ..saved.clone()
        };
        assert!(restore(&both, POINTER, Some(&select), &monitors, &[]).is_some());
    }

    #[test]
    fn a_session_without_sources_restores_with_none() {
        let saved = Restored {
            devices: KEYBOARD,
            clipboard: false,
            sources: vec![Saved::Monitor { key: "gone".into() }],
        };
        assert_eq!(restore(&saved, KEYBOARD, None, &[], &[]), Some(Vec::new()));
    }

    #[test]
    fn a_stream_is_found_in_pw_dump_by_node_id() {
        let dump = r#"[
            {"id": 41, "type": "PipeWire:Interface:Port", "info": {"props": {"object.serial": 5}}},
            {"id": 42, "type": "PipeWire:Interface:Node",
             "info": {"props": {"object.serial": 1234, "node.name": "niri"}}}
        ]"#;
        assert_eq!(serial_in_dump(dump, 42), Some(1234));
        // Only nodes count, and only the one asked for.
        assert_eq!(serial_in_dump(dump, 41), None);
        assert_eq!(serial_in_dump(dump, 43), None);
        assert_eq!(serial_in_dump("[]", 42), None);
        assert_eq!(serial_in_dump("", 42), None);
    }

    #[test]
    fn a_serial_printed_as_a_string_still_reads() {
        let dump = r#"[{"id": 7, "type": "PipeWire:Interface:Node",
            "info": {"props": {"object.serial": "98765432101"}}}]"#;
        assert_eq!(serial_in_dump(dump, 7), Some(98_765_432_101));
    }

    #[test]
    fn restore_data_of_another_backend_is_ignored() {
        let foreign: OwnedVariant = Variant::Structure(
            Structure::builder()
                .add_field("GNOME".to_string())
                .add_field(RESTORE_VERSION)
                .append_field(Variant::Variant(Box::new(Variant::U32(1))))
                .build()
                .expect("a structure"),
        )
        .try_into()
        .expect("owned");
        assert_eq!(decode_restore(&foreign), None);
    }

    #[test]
    fn a_monitor_is_found_by_identity_not_port() {
        let monitors = [
            monitor("DP-2", "DEL 0x1234 SN1"),
            monitor("eDP-1", "BOE 0x0A85 x"),
        ];
        let saved = [Saved::Monitor {
            key: "DEL 0x1234 SN1".into(),
        }];
        let resolved = resolve(&saved, &selection(MONITOR, false), &monitors, &[]);
        assert_eq!(resolved, Some(vec![Source::Monitor(monitors[0].clone())]));
    }

    #[test]
    fn a_missing_monitor_means_asking_again() {
        let saved = [Saved::Monitor { key: "gone".into() }];
        let monitors = [monitor("eDP-1", "BOE 0x0A85 x")];
        assert_eq!(
            resolve(&saved, &selection(MONITOR, false), &monitors, &[]),
            None
        );
    }

    #[test]
    fn restoring_respects_what_the_request_allows() {
        let monitors = [monitor("eDP-1", "k")];
        let windows = [window(1, "a", "t")];
        let saved_monitor = [Saved::Monitor { key: "k".into() }];
        let saved_window = [Saved::Window {
            app_id: "a".into(),
            title: "t".into(),
        }];
        assert_eq!(
            resolve(
                &saved_monitor,
                &selection(WINDOW, false),
                &monitors,
                &windows
            ),
            None
        );
        assert_eq!(
            resolve(
                &saved_window,
                &selection(MONITOR, false),
                &monitors,
                &windows
            ),
            None
        );
        let two = [saved_monitor[0].clone(), saved_window[0].clone()];
        assert_eq!(
            resolve(
                &two,
                &selection(MONITOR | WINDOW, false),
                &monitors,
                &windows
            ),
            None
        );
        assert!(
            resolve(
                &two,
                &selection(MONITOR | WINDOW, true),
                &monitors,
                &windows
            )
            .is_some()
        );
    }

    #[test]
    fn a_window_is_found_by_app_and_closest_title() {
        let windows = [
            window(1, "term", "build"),
            window(2, "term", "editing notes.md"),
            window(3, "other", "editing notes.md"),
        ];
        let saved = [Saved::Window {
            app_id: "term".into(),
            title: "editing notes.txt".into(),
        }];
        let resolved = resolve(&saved, &selection(WINDOW, false), &[], &windows);
        assert_eq!(resolved, Some(vec![Source::Window(windows[1].clone())]));
    }

    #[test]
    fn a_far_title_only_counts_for_the_apps_sole_window() {
        let saved = [Saved::Window {
            app_id: "browser".into(),
            title: "Inbox".into(),
        }];
        let sole = [window(1, "browser", "Completely different page")];
        assert!(resolve(&saved, &selection(WINDOW, false), &[], &sole).is_some());
        let two = [
            window(1, "browser", "Completely different page"),
            window(2, "browser", "Another unrelated tab"),
        ];
        assert_eq!(resolve(&saved, &selection(WINDOW, false), &[], &two), None);
    }

    #[test]
    fn one_window_is_never_restored_twice() {
        let windows = [window(1, "term", "work")];
        let saved = [
            Saved::Window {
                app_id: "term".into(),
                title: "work".into(),
            },
            Saved::Window {
                app_id: "term".into(),
                title: "work".into(),
            },
        ];
        assert_eq!(
            resolve(&saved, &selection(WINDOW, true), &[], &windows),
            None
        );
    }

    #[test]
    fn titles_lose_bidi_isolates() {
        assert_eq!(
            clean_title("\u{2068}Scaricati\u{2069} — skwir"),
            "Scaricati — skwir"
        );
    }

    #[test]
    fn cursor_modes_map_to_the_compositors() {
        assert_eq!(compositor_cursor_mode(1), 0);
        assert_eq!(compositor_cursor_mode(2), 1);
        assert_eq!(compositor_cursor_mode(4), 2);
    }
}
