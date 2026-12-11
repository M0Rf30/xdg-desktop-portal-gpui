//! `org.freedesktop.impl.portal.RemoteDesktop`: letting an app type, click and scroll for
//! the user, optionally together with a screen cast.
//!
//! The session registry is [`super::screencast`]'s: the frontend selects sources for a
//! remote-desktop session through `ScreenCast.SelectSources`, so `Start` finds them in the
//! session and asks for them in the same dialog as the permission for the devices (the user
//! may grant only some of the requested ones), starts the cast, and answers with the devices
//! and the `streams`.
//!
//! Input goes through [`crate::virtual_input`]: one injector (a Wayland connection with a
//! virtual keyboard and pointer) per started session, created for the granted devices and
//! dropped with the session, which lifts every key and button still held. Absolute positions
//! arrive in a stream's coordinate space: a monitor's is its logical size, mapped onto the
//! `wl_output` of that connector. A window's is mapped through niri's IPC, which reports the
//! position of floating windows only; for a tiled window niri does not say where on the
//! screen it is, so absolute motion on its stream is refused.
//!
//! No touchscreen is offered: neither niri nor the protocols it implements can inject touch
//! points. `ConnectToEIS` and the clipboard are other interfaces' work; [`Remote`] has the
//! state they hook into.

use std::{
    collections::HashMap,
    io::{BufRead, BufReader, Write},
    os::unix::net::UnixStream,
    sync::{Arc, Mutex, OnceLock},
    time::{Duration, Instant},
};

use serde_json::Value;
use zbus::{Connection, OwnedObjectPath, OwnedVariant, fdo};

use super::screencast::{
    Answer, Ask, Sessions, Source, State, Stream, decide, decode_restore, encode_restore, lock,
    open_session, start_sources, streams_value, variant,
};
use crate::{
    bridge::{Ui, unblock},
    request::{self, Results},
    virtual_input::{self, Axis, Devices, Injector},
};

/// Device types, as in the portal's `types` option and `AvailableDeviceTypes`.
pub(super) const KEYBOARD: u32 = 1;
pub(super) const POINTER: u32 = 2;
const TOUCHSCREEN: u32 = 4;
const ALL_DEVICES: u32 = KEYBOARD | POINTER | TOUCHSCREEN;

/// What the frontend reads in `version`.
const VERSION: u32 = 2;

/// How long the windows niri reported are trusted for absolute motion: motion arrives many
/// times a second, a window moves rarely.
const SNAPSHOT_TTL: Duration = Duration::from_millis(250);

/// A remote-desktop session's part of its [`State`].
#[derive(Default)]
pub(super) struct Remote {
    /// The device types `SelectDevices` asked for; `None` until it ran (the portal's default
    /// is all of them).
    devices: Option<u32>,
    started: Option<Arc<Started>>,
    /// Whether the session's clipboard is on, which `Start` reports. Nothing turns it on yet:
    /// the Clipboard interface will, once it exists.
    pub clipboard_enabled: bool,
}

/// A started session: what the user allowed, and the means to act on it.
struct Started {
    /// The device types the user granted.
    granted: u32,
    injector: Injector,
    /// What each stream's absolute positions mean, by PipeWire node.
    targets: HashMap<u32, Target>,
    /// niri's view of its windows, for the window streams.
    niri: Mutex<Option<Arc<Snapshot>>>,
}

/// What a stream's coordinates are relative to.
#[derive(Clone, Debug, PartialEq)]
enum Target {
    /// A monitor, whose positions run over its logical `size`.
    Monitor { connector: String, size: (f64, f64) },
    /// A window; its place on the screen comes from niri.
    Window(u64),
}

impl Target {
    /// `None` for a source whose positions cannot be mapped: a virtual monitor has no
    /// `wl_output` to move over, and a monitor without a size has no extent.
    fn of(stream: &Stream) -> Option<(u32, Target)> {
        let target = match &stream.source {
            Source::Monitor(monitor) => {
                let (width, height) = stream.size?;
                Target::Monitor {
                    connector: monitor.connector.clone(),
                    size: (f64::from(width), f64::from(height)),
                }
            }
            Source::Window(window) => Target::Window(window.id),
            Source::Virtual => return None,
        };
        Some((stream.node, target))
    }
}

/// A position for [`Injector::pointer_motion_absolute`].
#[derive(Debug, PartialEq)]
struct Mapped {
    output: String,
    x: f64,
    y: f64,
    width: f64,
    height: f64,
}

/// Where a window is on its output, in logical pixels.
#[derive(Debug, PartialEq)]
struct Placement {
    output: String,
    /// The window's top left, relative to the output.
    origin: (f64, f64),
    /// The window's size.
    size: (f64, f64),
    /// The output's logical size.
    extent: (f64, f64),
}

/// Maps the stream position (`x`, `y`) of `target`; `placement` is the window's, for a window.
fn map_absolute(target: &Target, placement: Option<&Placement>, x: f64, y: f64) -> Option<Mapped> {
    match (target, placement) {
        (Target::Monitor { connector, size }, _) => Some(Mapped {
            output: connector.clone(),
            x,
            y,
            width: size.0,
            height: size.1,
        }),
        (Target::Window(_), Some(place)) => Some(Mapped {
            output: place.output.clone(),
            // The pointer stays inside the shared window.
            x: place.origin.0 + x.clamp(0.0, place.size.0),
            y: place.origin.1 + y.clamp(0.0, place.size.1),
            width: place.extent.0,
            height: place.extent.1,
        }),
        (Target::Window(_), None) => None,
    }
}

// niri's window geometry

/// What niri's IPC said about windows, workspaces and outputs at one moment.
struct Snapshot {
    at: Instant,
    windows: Value,
    workspaces: Value,
    outputs: Value,
}

/// Asks niri for `request` over its IPC socket and returns the reply's payload.
fn niri_request(stream: &mut BufReader<UnixStream>, request: &str) -> std::io::Result<Value> {
    writeln!(stream.get_mut(), "\"{request}\"")?;
    let mut line = String::new();
    stream.read_line(&mut line)?;
    let reply: Value = serde_json::from_str(&line).map_err(std::io::Error::other)?;
    match &reply["Ok"][request] {
        Value::Null => Err(std::io::Error::other(format!(
            "niri refused {request}: {reply}"
        ))),
        payload => Ok(payload.clone()),
    }
}

fn fetch_snapshot() -> std::io::Result<Snapshot> {
    let socket = std::env::var_os("NIRI_SOCKET")
        .ok_or_else(|| std::io::Error::other("NIRI_SOCKET is not set"))?;
    let mut stream = BufReader::new(UnixStream::connect(socket)?);
    Ok(Snapshot {
        at: Instant::now(),
        windows: niri_request(&mut stream, "Windows")?,
        workspaces: niri_request(&mut stream, "Workspaces")?,
        outputs: niri_request(&mut stream, "Outputs")?,
    })
}

fn pair(value: &Value) -> Option<(f64, f64)> {
    Some((value.get(0)?.as_f64()?, value.get(1)?.as_f64()?))
}

/// Where window `id` is, or why niri's IPC cannot say.
fn place_window(snapshot: &Snapshot, id: u64) -> Result<Placement, String> {
    let window = snapshot
        .windows
        .as_array()
        .and_then(|all| all.iter().find(|w| w["id"] == id))
        .ok_or("the window is gone")?;
    let layout = &window["layout"];
    let tile = pair(&layout["tile_pos_in_workspace_view"])
        .ok_or("niri does not report where a tiled window is on the screen")?;
    let offset = pair(&layout["window_offset_in_tile"]).unwrap_or((0.0, 0.0));
    let size = pair(&layout["window_size"]).ok_or("niri reported no window size")?;
    let workspace = snapshot
        .workspaces
        .as_array()
        .and_then(|all| all.iter().find(|w| w["id"] == window["workspace_id"]))
        .ok_or("the window's workspace is gone")?;
    if workspace["is_active"] != true {
        return Err("the window's workspace is not on screen".into());
    }
    let output = workspace["output"]
        .as_str()
        .ok_or("the window's workspace is on no output")?;
    let logical = &snapshot.outputs[output]["logical"];
    let extent = (
        logical["width"]
            .as_f64()
            .ok_or("niri reported no output size")?,
        logical["height"]
            .as_f64()
            .ok_or("niri reported no output size")?,
    );
    Ok(Placement {
        output: output.to_owned(),
        origin: (tile.0 + offset.0, tile.1 + offset.1),
        size,
        extent,
    })
}

impl Started {
    /// niri's current view, refreshed when older than [`SNAPSHOT_TTL`].
    async fn snapshot(&self) -> std::io::Result<Arc<Snapshot>> {
        let cached = self.niri.lock().unwrap_or_else(|e| e.into_inner()).clone();
        if let Some(fresh) = cached.filter(|s| s.at.elapsed() < SNAPSHOT_TTL) {
            return Ok(fresh);
        }
        let fresh = Arc::new(unblock(fetch_snapshot).await?);
        *self.niri.lock().unwrap_or_else(|e| e.into_inner()) = Some(fresh.clone());
        Ok(fresh)
    }

    /// The position (`x`, `y`) of `stream`, mapped for the injector; an error saying why not.
    async fn map(&self, stream: u32, x: f64, y: f64) -> fdo::Result<Mapped> {
        let target = self
            .targets
            .get(&stream)
            .ok_or_else(|| fdo::Error::InvalidArgs(format!("{stream} is not a mappable stream")))?;
        let placement = match target {
            Target::Window(id) => {
                let snapshot = self
                    .snapshot()
                    .await
                    .map_err(|e| fdo::Error::Failed(format!("cannot ask niri: {e}")))?;
                Some(place_window(&snapshot, *id).map_err(fdo::Error::Failed)?)
            }
            Target::Monitor { .. } => None,
        };
        map_absolute(target, placement.as_ref(), x, y)
            .ok_or_else(|| fdo::Error::Failed("the stream has no position mapping".into()))
    }
}

// Arguments

/// A key or button state argument: 0 released, 1 pressed.
fn pressed(state: u32) -> fdo::Result<bool> {
    match state {
        0 => Ok(false),
        1 => Ok(true),
        _ => Err(fdo::Error::InvalidArgs(format!("{state} is not a state"))),
    }
}

/// An evdev code argument, which the portal types as signed.
fn code(value: i32) -> fdo::Result<u32> {
    u32::try_from(value).map_err(|_| fdo::Error::InvalidArgs(format!("{value} is not a code")))
}

fn axis(value: u32) -> fdo::Result<Axis> {
    match value {
        0 => Ok(Axis::Vertical),
        1 => Ok(Axis::Horizontal),
        _ => Err(fdo::Error::InvalidArgs(format!("{value} is not an axis"))),
    }
}

/// The device types the compositor can inject, asked once.
async fn available_devices() -> u32 {
    static DEVICES: OnceLock<u32> = OnceLock::new();
    if let Some(devices) = DEVICES.get() {
        return *devices;
    }
    let Devices { keyboard, pointer } = unblock(virtual_input::available).await;
    *DEVICES.get_or_init(|| {
        let keyboard = if keyboard { KEYBOARD } else { 0 };
        let pointer = if pointer { POINTER } else { 0 };
        keyboard | pointer
    })
}

// The interface

pub struct Portal {
    ui: Ui,
    sessions: Sessions,
}

impl Portal {
    pub fn new(ui: Ui, sessions: Sessions) -> Self {
        Self { ui, sessions }
    }

    /// The started session `session`, if the user granted it `device`.
    fn started(&self, session: &OwnedObjectPath, device: u32) -> fdo::Result<Arc<Started>> {
        let sessions = lock(&self.sessions);
        let started = sessions
            .get(session)
            .and_then(|state| state.remote.as_ref())
            .ok_or_else(|| {
                fdo::Error::Failed(format!("{session} is not a remote desktop session"))
            })?
            .started
            .clone()
            .ok_or_else(|| fdo::Error::Failed(format!("{session} is not started")))?;
        if started.granted & device == 0 {
            return Err(fdo::Error::AccessDenied(
                "the user did not allow this kind of device".into(),
            ));
        }
        Ok(started)
    }
}

#[zbus::interface(name = "org.freedesktop.impl.portal.RemoteDesktop")]
impl Portal {
    #[zbus(property, name = "version")]
    fn version(&self) -> u32 {
        VERSION
    }

    #[zbus(property)]
    async fn available_device_types(&self) -> u32 {
        available_devices().await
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
            let session = session_handle.to_string();
            let state = State::new(Some(Remote::default()));
            if !open_session(&connection_for_work, &sessions, session_handle, state).await {
                return request::failed();
            }
            let mut results = Results::new();
            results.insert("session".into(), variant(session));
            (request::SUCCESS, results)
        };
        request::run(connection, handle, work).await
    }

    #[zbus(out_args("response", "results"))]
    async fn select_devices(
        &self,
        #[zbus(connection)] connection: &Connection,
        handle: OwnedObjectPath,
        session_handle: OwnedObjectPath,
        _app_id: String,
        options: HashMap<String, OwnedVariant>,
    ) -> (u32, Results) {
        let sessions = self.sessions.clone();
        let work = async move {
            let types = options
                .get("types")
                .and_then(|v| u32::try_from(v.try_clone().ok()?).ok())
                .unwrap_or(ALL_DEVICES);
            let types = types & available_devices().await;
            if types == 0 {
                log::warn!("none of the requested device types can be injected");
                return request::failed();
            }
            let persist_mode = options
                .get("persist_mode")
                .and_then(|v| u32::try_from(v.try_clone().ok()?).ok())
                .unwrap_or(0);
            let restore = options.get("restore_data").and_then(decode_restore);

            let mut sessions = lock(&sessions);
            let Some(state) = sessions.get_mut(&session_handle) else {
                log::warn!("devices selected on unknown session {session_handle}");
                return request::failed();
            };
            let Some(remote) = state.remote.as_mut() else {
                log::warn!("session {session_handle} is not a remote desktop session");
                return request::failed();
            };
            remote.devices = Some(types);
            state.persist_mode = persist_mode;
            state.restore = restore;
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
        options: HashMap<String, OwnedVariant>,
    ) -> (u32, Results) {
        let ui = self.ui.clone();
        let sessions = self.sessions.clone();
        let connection_for_work = connection.clone();
        let work = async move {
            let connection = connection_for_work;
            let (devices, select, persist_mode, restore, clipboard_enabled) = {
                let sessions = lock(&sessions);
                let Some(state) = sessions.get(&session_handle) else {
                    log::warn!("start of unknown session {session_handle}");
                    return request::failed();
                };
                let Some(remote) = &state.remote else {
                    log::warn!("session {session_handle} is not a remote desktop session");
                    return request::failed();
                };
                if remote.started.is_some() {
                    log::warn!("session {session_handle} is already started");
                    return request::failed();
                }
                (
                    remote.devices.unwrap_or(ALL_DEVICES),
                    state.select,
                    state.persist_mode,
                    state.restore.clone(),
                    remote.clipboard_enabled,
                )
            };
            let persist_mode = options
                .get("persist_mode")
                .and_then(|v| u32::try_from(v.try_clone().ok()?).ok())
                .unwrap_or(persist_mode);
            let devices = devices & available_devices().await;
            if devices == 0 {
                log::warn!("none of the requested device types can be injected");
                return request::failed();
            }

            let ask = Ask {
                app_id,
                select,
                devices,
                persist_mode,
                restore,
            };
            let Some(Answer {
                sources,
                devices: granted,
                persist_mode,
            }) = decide(&ui, &connection, ask).await
            else {
                return request::cancelled();
            };

            let wanted = Devices {
                keyboard: granted & KEYBOARD != 0,
                pointer: granted & POINTER != 0,
            };
            let injector = match unblock(move || Injector::connect(wanted)).await {
                Ok(injector) => injector,
                Err(e) => {
                    log::warn!("cannot inject input: {e}");
                    return request::failed();
                }
            };
            let streams = match select {
                Some(select) => {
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
                    streams
                }
                None => Vec::new(),
            };

            let mut results = Results::new();
            results.insert("devices".into(), variant(granted));
            results.insert("clipboard_enabled".into(), variant(clipboard_enabled));
            if select.is_some() {
                match streams_value(&streams) {
                    Ok(value) => {
                        results.insert("streams".into(), value);
                    }
                    Err(e) => {
                        log::warn!("cannot describe the streams: {e}");
                        return request::failed();
                    }
                }
            }
            if persist_mode != 0 {
                match encode_restore(granted, &sources) {
                    Ok(data) => {
                        results.insert("persist_mode".into(), variant(persist_mode));
                        results.insert("restore_data".into(), data);
                    }
                    Err(e) => log::warn!("cannot remember the selection: {e}"),
                }
            }

            let started = Started {
                granted,
                injector,
                targets: streams.iter().filter_map(Target::of).collect(),
                niri: Mutex::new(None),
            };
            let mut sessions = lock(&sessions);
            let Some(remote) = sessions
                .get_mut(&session_handle)
                .and_then(|state| state.remote.as_mut())
            else {
                log::warn!("session {session_handle} closed while starting");
                return request::failed();
            };
            remote.started = Some(Arc::new(started));
            (request::SUCCESS, results)
        };
        request::run(connection, handle, work).await
    }

    async fn notify_pointer_motion(
        &self,
        session_handle: OwnedObjectPath,
        _options: HashMap<String, OwnedVariant>,
        dx: f64,
        dy: f64,
    ) -> fdo::Result<()> {
        self.started(&session_handle, POINTER)?
            .injector
            .pointer_motion(dx, dy);
        Ok(())
    }

    async fn notify_pointer_motion_absolute(
        &self,
        session_handle: OwnedObjectPath,
        _options: HashMap<String, OwnedVariant>,
        stream: u32,
        x: f64,
        y: f64,
    ) -> fdo::Result<()> {
        let started = self.started(&session_handle, POINTER)?;
        let at = started.map(stream, x, y).await?;
        started
            .injector
            .pointer_motion_absolute(Some(&at.output), at.x, at.y, at.width, at.height);
        Ok(())
    }

    async fn notify_pointer_button(
        &self,
        session_handle: OwnedObjectPath,
        _options: HashMap<String, OwnedVariant>,
        button: i32,
        state: u32,
    ) -> fdo::Result<()> {
        let (button, state) = (code(button)?, pressed(state)?);
        self.started(&session_handle, POINTER)?
            .injector
            .button(button, state);
        Ok(())
    }

    async fn notify_pointer_axis(
        &self,
        session_handle: OwnedObjectPath,
        options: HashMap<String, OwnedVariant>,
        dx: f64,
        dy: f64,
    ) -> fdo::Result<()> {
        let finish = options
            .get("finish")
            .and_then(|v| bool::try_from(v.try_clone().ok()?).ok())
            .unwrap_or(false);
        self.started(&session_handle, POINTER)?
            .injector
            .scroll(dx, dy, finish);
        Ok(())
    }

    async fn notify_pointer_axis_discrete(
        &self,
        session_handle: OwnedObjectPath,
        _options: HashMap<String, OwnedVariant>,
        axis_number: u32,
        steps: i32,
    ) -> fdo::Result<()> {
        let axis = axis(axis_number)?;
        self.started(&session_handle, POINTER)?
            .injector
            .scroll_discrete(axis, steps);
        Ok(())
    }

    async fn notify_keyboard_keycode(
        &self,
        session_handle: OwnedObjectPath,
        _options: HashMap<String, OwnedVariant>,
        keycode: i32,
        state: u32,
    ) -> fdo::Result<()> {
        let (keycode, state) = (code(keycode)?, pressed(state)?);
        self.started(&session_handle, KEYBOARD)?
            .injector
            .key(keycode, state);
        Ok(())
    }

    async fn notify_keyboard_keysym(
        &self,
        session_handle: OwnedObjectPath,
        _options: HashMap<String, OwnedVariant>,
        keysym: i32,
        state: u32,
    ) -> fdo::Result<()> {
        // Keysyms above 0x7fffffff (none are assigned) arrive as negative numbers.
        let state = pressed(state)?;
        self.started(&session_handle, KEYBOARD)?
            .injector
            .keysym(keysym as u32, state);
        Ok(())
    }

    // Touch is never granted (see the module docs), so these only say so.

    async fn notify_touch_down(
        &self,
        session_handle: OwnedObjectPath,
        _options: HashMap<String, OwnedVariant>,
        _stream: u32,
        _slot: u32,
        _x: f64,
        _y: f64,
    ) -> fdo::Result<()> {
        self.started(&session_handle, TOUCHSCREEN).map(drop)
    }

    async fn notify_touch_motion(
        &self,
        session_handle: OwnedObjectPath,
        _options: HashMap<String, OwnedVariant>,
        _stream: u32,
        _slot: u32,
        _x: f64,
        _y: f64,
    ) -> fdo::Result<()> {
        self.started(&session_handle, TOUCHSCREEN).map(drop)
    }

    async fn notify_touch_up(
        &self,
        session_handle: OwnedObjectPath,
        _options: HashMap<String, OwnedVariant>,
        _slot: u32,
    ) -> fdo::Result<()> {
        self.started(&session_handle, TOUCHSCREEN).map(drop)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn snapshot(windows: Value) -> Snapshot {
        Snapshot {
            at: Instant::now(),
            windows,
            workspaces: json!([
                {"id": 1, "output": "eDP-1", "is_active": true},
                {"id": 2, "output": "eDP-1", "is_active": false},
            ]),
            outputs: json!({
                "eDP-1": {"logical": {"x": 0, "y": 0, "width": 1536, "height": 864}},
            }),
        }
    }

    fn window(id: u64, workspace: u64, tile_pos: Value) -> Value {
        json!({
            "id": id,
            "workspace_id": workspace,
            "layout": {
                "tile_pos_in_workspace_view": tile_pos,
                "window_offset_in_tile": [2.0, 3.0],
                "window_size": [800, 600],
                "tile_size": [804.0, 604.0],
            },
        })
    }

    #[test]
    fn a_monitor_position_is_sent_over_the_monitors_own_size() {
        let target = Target::Monitor {
            connector: "eDP-1".into(),
            size: (1536.0, 864.0),
        };
        assert_eq!(
            map_absolute(&target, None, 100.5, 40.0),
            Some(Mapped {
                output: "eDP-1".into(),
                x: 100.5,
                y: 40.0,
                width: 1536.0,
                height: 864.0,
            })
        );
    }

    #[test]
    fn a_floating_window_position_is_offset_by_its_place_on_the_output() {
        let snapshot = snapshot(json!([window(7, 1, json!([100.0, 50.0]))]));
        let place = place_window(&snapshot, 7).expect("a floating window is placed");
        assert_eq!(
            place,
            Placement {
                output: "eDP-1".into(),
                origin: (102.0, 53.0),
                size: (800.0, 600.0),
                extent: (1536.0, 864.0),
            }
        );
        let mapped = map_absolute(&Target::Window(7), Some(&place), 10.0, 20.0);
        assert_eq!(
            mapped,
            Some(Mapped {
                output: "eDP-1".into(),
                x: 112.0,
                y: 73.0,
                width: 1536.0,
                height: 864.0,
            })
        );
    }

    #[test]
    fn the_pointer_stays_inside_the_shared_window() {
        let snapshot = snapshot(json!([window(7, 1, json!([100.0, 50.0]))]));
        let place = place_window(&snapshot, 7).expect("placed");
        let mapped = map_absolute(&Target::Window(7), Some(&place), -30.0, 9000.0).expect("mapped");
        assert_eq!((mapped.x, mapped.y), (102.0, 653.0));
    }

    #[test]
    fn a_tiled_window_has_no_known_position() {
        let snapshot = snapshot(json!([window(7, 1, Value::Null)]));
        assert!(place_window(&snapshot, 7).is_err());
        assert_eq!(map_absolute(&Target::Window(7), None, 1.0, 1.0), None);
    }

    #[test]
    fn a_window_off_screen_or_gone_is_not_placed() {
        let snapshot = snapshot(json!([window(7, 2, json!([0.0, 0.0]))]));
        assert!(place_window(&snapshot, 7).is_err(), "inactive workspace");
        assert!(place_window(&snapshot, 8).is_err(), "unknown window");
    }

    #[test]
    fn states_axes_and_codes_are_checked() {
        assert_eq!(pressed(0).ok(), Some(false));
        assert_eq!(pressed(1).ok(), Some(true));
        assert!(pressed(2).is_err());
        assert_eq!(axis(0).ok(), Some(Axis::Vertical));
        assert_eq!(axis(1).ok(), Some(Axis::Horizontal));
        assert!(axis(2).is_err());
        assert_eq!(code(272).ok(), Some(272));
        assert!(code(-1).is_err());
    }
}
