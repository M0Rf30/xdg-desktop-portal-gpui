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
//! `wl_output` of that connector. A window's is mapped through where the compositor has the
//! window, which no Wayland protocol says, so it comes from the compositor's IPC:
//!
//! * niri reports the position of floating windows only; for a tiled window it does not say
//!   where on the screen it is, so absolute motion on its stream is refused.
//! * sway (`GET_TREE`) and Hyprland (`j/clients`) report every window's geometry; the window
//!   is found by the app id and title of its stream, and is refused when that matches no
//!   window or several.
//! * Other compositors have no such IPC here: absolute motion on a window stream is refused
//!   with an error saying so. Relative motion, keys and scrolling are not affected.
//!
//! The monitors' layout is [`crate::outputs`]'s, from `wl_output` and `xdg-output`, which every
//! compositor (niri included) implements.
//!
//! The `Notify*` calls of a session are injected in the order they arrive, even when one of
//! them has to ask where a window is first.
//!
//! `ConnectToEIS` gives the app an EIS connection ([`crate::eis`]) to the same injector,
//! instead of the `Notify*` calls: like the frontend, a session that has connected refuses
//! them from then on, and connects only once. Its absolute pointer reaches the monitors the
//! session shares (every monitor when it shares nothing), as the compositor lays them out.
//!
//! No touchscreen is offered: none of the protocols the compositors implement can inject
//! touch points.
//!
//! The clipboard is [`super::clipboard`]'s: `RequestClipboard` marks the session, `Start` asks
//! the user about it in the same dialog as the devices, and the clipboard connection made
//! for a started session lives in [`Remote::clipboard`] until the session closes.

use std::{
    collections::HashMap,
    io::{BufRead, BufReader, Write},
    os::unix::net::UnixStream,
    sync::{Arc, Mutex, OnceLock},
    time::{Duration, Instant},
};

use futures::channel::oneshot;
use serde_json::Value;
use zbus::{Connection, OwnedObjectPath, OwnedVariant, fdo, message::Header};

use super::clipboard;
use super::screencast::{
    Answer, Ask, Sessions, Source, State, Stream, WindowId, closed_by_compositor, decide,
    decode_restore, encode_restore, lock, open_session, start_sources, streams_value, variant,
};
use crate::{
    bridge::{Ui, unblock},
    compositor::{self, Compositor, hyprland, sway},
    data_control::Clipboard,
    dialog, eis, frontend, outputs,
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

/// How long the windows the compositor reported are trusted for absolute motion: motion
/// arrives many times a second, a window moves rarely.
const SNAPSHOT_TTL: Duration = Duration::from_millis(250);

/// A remote-desktop session's part of its [`State`].
#[derive(Default)]
pub(super) struct Remote {
    /// The device types `SelectDevices` asked for; `None` until it ran (the portal's default
    /// is all of them).
    devices: Option<u32>,
    started: Option<Arc<Started>>,
    /// `RequestClipboard` was called: `Start` offers the user to share the clipboard.
    clipboard_requested: bool,
    /// The session's clipboard, once it started with the user's consent; `Start` reports
    /// its presence as `clipboard_enabled`.
    pub clipboard: Option<Arc<Clipboard>>,
}

impl Remote {
    /// Marks the session as wanting the clipboard. Only before it starts: the user is
    /// asked about it once, with the devices.
    pub fn request_clipboard(&mut self) -> Result<(), String> {
        if self.started.is_some() {
            return Err("the clipboard must be requested before the session starts".into());
        }
        self.clipboard_requested = true;
        Ok(())
    }
}

/// A started session: what the user allowed, and the means to act on it.
struct Started {
    /// The EIS server, which has to end before the injector it drives.
    eis: Mutex<Eis>,
    /// The device types the user granted.
    granted: u32,
    injector: Arc<Injector>,
    /// The monitors the session shares, `None` when it shares no screen.
    shared: Option<Vec<Shared>>,
    /// What each stream's absolute positions mean, by PipeWire node.
    targets: HashMap<u32, Target>,
    /// The compositor, which decides where a window's geometry comes from.
    compositor: Compositor,
    /// The compositor's view of its windows, for the window streams.
    windows: Mutex<Option<Arc<Snapshot>>>,
    /// The line the `Notify*` calls wait in.
    turns: Turns,
}

/// A line for the `Notify*` calls of one session, which have to reach the compositor in the
/// order they were made. zbus starts a task for each in the order they arrive, but one that
/// has to ask where a window is would be overtaken by those behind it. A place in the line is
/// taken when it is asked for, not when first waited on, which makes it first come, first
/// served (`futures::lock::Mutex` is not).
#[derive(Default)]
struct Turns(Mutex<Option<oneshot::Receiver<()>>>);

/// The right to inject; the next in line has it once this is dropped.
struct Turn {
    _done: oneshot::Sender<()>,
}

impl Turns {
    fn wait(&self) -> impl Future<Output = Turn> {
        let (done, behind) = oneshot::channel();
        let ahead = self
            .0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .replace(behind);
        async move {
            if let Some(ahead) = ahead {
                // Nothing is ever sent: this ends as the turn ahead is dropped.
                let _ = ahead.await;
            }
            Turn { _done: done }
        }
    }
}

/// A session's EIS connection.
enum Eis {
    Idle,
    /// `ConnectToEIS` is making the server; a second call must not start another.
    Connecting,
    /// Dropping the server disconnects the client.
    Serving {
        _server: eis::Server,
    },
}

/// A monitor stream of the session.
#[derive(Clone, Debug, PartialEq)]
struct Shared {
    connector: String,
    mapping_id: Option<String>,
}

impl Shared {
    fn of(stream: &Stream) -> Option<Self> {
        match &stream.source {
            Source::Monitor(monitor) => Some(Self {
                connector: monitor.connector.clone(),
                mapping_id: stream.mapping_id(),
            }),
            Source::Window(_) | Source::Virtual => None,
        }
    }
}

/// What a stream's coordinates are relative to.
#[derive(Clone, Debug, PartialEq)]
enum Target {
    /// A monitor, whose positions run over its logical `size`.
    Monitor { connector: String, size: (f64, f64) },
    /// A window; its place on the screen comes from the compositor's IPC. The app id and
    /// title find it among the windows of compositors that do not number them like niri.
    Window {
        id: WindowId,
        app_id: String,
        title: String,
    },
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
            Source::Window(window) => Target::Window {
                id: window.id.clone(),
                app_id: window.app_id.clone(),
                title: window.title.clone(),
            },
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
        (Target::Window { .. }, Some(place)) => Some(Mapped {
            output: place.output.clone(),
            // The pointer stays inside the shared window.
            x: place.origin.0 + x.clamp(0.0, place.size.0),
            y: place.origin.1 + y.clamp(0.0, place.size.1),
            width: place.extent.0,
            height: place.extent.1,
        }),
        (Target::Window { .. }, None) => None,
    }
}

// Window geometry

/// A window and where it is in the compositor's logical layout.
#[derive(Debug, PartialEq)]
struct Located {
    app_id: String,
    title: String,
    /// The window's own pixels, without decoration: left, top, width, height.
    rect: (f64, f64, f64, f64),
    /// The window is on a workspace that is shown.
    visible: bool,
}

/// What a compositor's IPC said about its windows at one moment.
enum Windows {
    /// niri's tiles and workspaces, which say where a floating window is on its output.
    Niri { windows: Value, workspaces: Value },
    /// Windows with their place in the layout, from sway or Hyprland.
    Located(Vec<Located>),
}

/// The windows' geometry and the monitors it is relative to, at one moment.
struct Snapshot {
    at: Instant,
    outputs: Vec<outputs::Output>,
    windows: Windows,
}

/// Where the geometry of a window comes from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Geometry {
    Niri,
    Sway,
    Hyprland,
}

impl Geometry {
    /// The IPC that knows where window `id` is on `compositor`, or why there is none.
    fn of(id: &WindowId, compositor: Compositor) -> Result<Self, String> {
        match (id, compositor) {
            // GNOME's window ids are niri's.
            (WindowId::Mutter(_), _) => Ok(Geometry::Niri),
            (WindowId::Foreign(_), Compositor::Sway) => Ok(Geometry::Sway),
            (WindowId::Foreign(_), Compositor::Hyprland) => Ok(Geometry::Hyprland),
            (WindowId::Foreign(_), other) => Err(format!(
                "{} cannot tell where a window is, so absolute motion on a window stream is not supported",
                other.name()
            )),
        }
    }

    /// Asks the compositor. Blocking.
    fn fetch(self) -> std::io::Result<Snapshot> {
        let windows = match self {
            Geometry::Niri => {
                let mut stream = niri_connect()?;
                Windows::Niri {
                    windows: niri_request(&mut stream, "Windows")?,
                    workspaces: niri_request(&mut stream, "Workspaces")?,
                }
            }
            Geometry::Sway => {
                let tree = sway::Ipc::connect()?.request(sway::GET_TREE, "")?;
                Windows::Located(sway_windows(&tree))
            }
            Geometry::Hyprland => Windows::Located(hyprland_windows(
                &hyprland::request_json("j/clients")?,
                &hyprland::request_json("j/monitors")?,
            )),
        };
        Ok(Snapshot {
            at: Instant::now(),
            outputs: outputs::list()?,
            windows,
        })
    }
}

/// Asks niri for `request` over its IPC socket and returns the reply's payload.
fn niri_request(stream: &mut BufReader<UnixStream>, request: &str) -> std::io::Result<Value> {
    // A stalled niri must not pin the calling thread forever.
    stream
        .get_ref()
        .set_read_timeout(Some(std::time::Duration::from_secs(2)))?;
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

fn niri_connect() -> std::io::Result<BufReader<UnixStream>> {
    let socket =
        compositor::niri_socket().ok_or_else(|| std::io::Error::other("NIRI_SOCKET is not set"))?;
    Ok(BufReader::new(UnixStream::connect(socket)?))
}

/// A desktop ID without `.desktop`, which is how the dialog and the stream name an app.
fn app_name(id: &str) -> String {
    id.strip_suffix(".desktop").unwrap_or(id).to_string()
}

/// The windows in sway's `GET_TREE`: the leaves, which are views. Their `rect` is where the
/// container is in the layout, decoration included, and `window_rect` the window inside it.
fn sway_windows(tree: &Value) -> Vec<Located> {
    fn visit(node: &Value, found: &mut Vec<Located>) {
        let children = ["nodes", "floating_nodes"]
            .into_iter()
            .filter_map(|key| node[key].as_array())
            .flatten()
            .collect::<Vec<_>>();
        for child in &children {
            visit(child, found);
        }
        if !children.is_empty() {
            return;
        }
        // Xwayland windows have a class instead of an app id.
        let app_id = node["app_id"]
            .as_str()
            .or_else(|| node["window_properties"]["class"].as_str());
        let (Some(app_id), Some(container), Some(inner)) = (
            app_id,
            rectangle(&node["rect"]),
            rectangle(&node["window_rect"]),
        ) else {
            return;
        };
        found.push(Located {
            app_id: app_name(app_id),
            title: node["name"].as_str().unwrap_or_default().to_string(),
            rect: (
                container.0 + inner.0,
                container.1 + inner.1,
                inner.2,
                inner.3,
            ),
            visible: node["visible"] == true,
        });
    }
    let mut found = Vec::new();
    visit(tree, &mut found);
    found
}

/// `{x, y, width, height}` as left, top, width, height.
fn rectangle(value: &Value) -> Option<(f64, f64, f64, f64)> {
    Some((
        value["x"].as_f64()?,
        value["y"].as_f64()?,
        value["width"].as_f64()?,
        value["height"].as_f64()?,
    ))
}

/// The windows in Hyprland's `j/clients`, which say where they are in the layout (`at`,
/// `size`); `monitors` (`j/monitors`) tell which workspaces are shown.
fn hyprland_windows(clients: &Value, monitors: &Value) -> Vec<Located> {
    let shown: Vec<i64> = monitors
        .as_array()
        .into_iter()
        .flatten()
        .flat_map(|monitor| {
            [
                monitor["activeWorkspace"]["id"].as_i64(),
                monitor["specialWorkspace"]["id"].as_i64(),
            ]
        })
        .flatten()
        .filter(|id| *id != 0)
        .collect();
    clients
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|client| {
            let (x, y) = pair(&client["at"])?;
            let (width, height) = pair(&client["size"])?;
            let workspace = client["workspace"]["id"].as_i64()?;
            Some(Located {
                app_id: app_name(client["class"].as_str()?),
                title: client["title"].as_str().unwrap_or_default().to_string(),
                rect: (x, y, width, height),
                visible: client["mapped"] == true
                    && client["hidden"] != true
                    && shown.contains(&workspace),
            })
        })
        .collect()
}

/// The regions of the absolute pointer from the monitors' layout: the ones in `shared` (all
/// of them when `None`), moved so that the layout starts at the origin, as EI offsets cannot
/// be negative.
fn eis_regions(layout: &[outputs::Output], shared: Option<&[Shared]>) -> Vec<eis::Region> {
    let mut found: Vec<(&outputs::Output, Option<String>)> = layout
        .iter()
        .filter(|o| o.width > 0 && o.height > 0)
        .filter_map(|output| {
            let mapping_id = match shared {
                None => None,
                Some(shared) => shared
                    .iter()
                    .find(|s| s.connector == output.name)?
                    .mapping_id
                    .clone(),
            };
            Some((output, mapping_id))
        })
        .collect();
    found.sort_by(|(a, _), (b, _)| (a.y, a.x, &a.name).cmp(&(b.y, b.x, &b.name)));
    let left = found.iter().map(|(o, _)| o.x).min().unwrap_or(0);
    let top = found.iter().map(|(o, _)| o.y).min().unwrap_or(0);
    found
        .into_iter()
        .filter_map(|(output, mapping_id)| {
            Some(eis::Region {
                x: u32::try_from(output.x - left).ok()?,
                y: u32::try_from(output.y - top).ok()?,
                output: output.name.clone(),
                width: u32::try_from(output.width).ok()?,
                height: u32::try_from(output.height).ok()?,
                scale: output.scale() as f32,
                mapping_id,
            })
        })
        .collect()
}

fn pair(value: &Value) -> Option<(f64, f64)> {
    Some((value.get(0)?.as_f64()?, value.get(1)?.as_f64()?))
}

/// The logical size of the output `name`.
fn extent_of(layout: &[outputs::Output], name: &str) -> Result<(f64, f64), String> {
    layout
        .iter()
        .find(|o| o.name == name)
        .map(|o| (f64::from(o.width), f64::from(o.height)))
        .ok_or_else(|| format!("the output {name} is gone"))
}

/// Where the window of `target` is, or why the compositor's IPC cannot say.
fn place_window(snapshot: &Snapshot, target: &Target) -> Result<Placement, String> {
    let Target::Window { id, app_id, title } = target else {
        return Err("the stream is not a window".into());
    };
    match (&snapshot.windows, id) {
        (
            Windows::Niri {
                windows,
                workspaces,
            },
            WindowId::Mutter(id),
        ) => place_niri_window(windows, workspaces, &snapshot.outputs, *id),
        (Windows::Located(windows), WindowId::Foreign(_)) => {
            let window = locate(windows, app_id, title)?;
            place_located(window, &snapshot.outputs)
        }
        _ => Err("the window belongs to another compositor than the geometry asked".into()),
    }
}

/// Where niri's window `id` is on its output.
fn place_niri_window(
    windows: &Value,
    workspaces: &Value,
    layout: &[outputs::Output],
    id: u64,
) -> Result<Placement, String> {
    let window = windows
        .as_array()
        .and_then(|all| all.iter().find(|w| w["id"] == id))
        .ok_or("the window is gone")?;
    let tile_layout = &window["layout"];
    let tile = pair(&tile_layout["tile_pos_in_workspace_view"])
        .ok_or("niri does not report where a tiled window is on the screen")?;
    let offset = pair(&tile_layout["window_offset_in_tile"]).unwrap_or((0.0, 0.0));
    let size = pair(&tile_layout["window_size"]).ok_or("niri reported no window size")?;
    let workspace = workspaces
        .as_array()
        .and_then(|all| all.iter().find(|w| w["id"] == window["workspace_id"]))
        .ok_or("the window's workspace is gone")?;
    if workspace["is_active"] != true {
        return Err("the window's workspace is not on screen".into());
    }
    let output = workspace["output"]
        .as_str()
        .ok_or("the window's workspace is on no output")?;
    Ok(Placement {
        output: output.to_owned(),
        origin: (tile.0 + offset.0, tile.1 + offset.1),
        size,
        extent: extent_of(layout, output)?,
    })
}

/// The window of an app and title among `windows`: the one with that title, else the app's
/// only one (titles change while a stream runs). Refused when it cannot be told which.
fn locate<'a>(windows: &'a [Located], app_id: &str, title: &str) -> Result<&'a Located, String> {
    let of_app: Vec<&Located> = windows.iter().filter(|w| w.app_id == app_id).collect();
    let titled: Vec<&Located> = of_app
        .iter()
        .copied()
        .filter(|w| w.title == title)
        .collect();
    match (titled.as_slice(), of_app.as_slice()) {
        ([only], _) | ([], [only]) => Ok(only),
        ([], []) => Err("the window is gone".into()),
        _ => Err("several windows match the stream's app and title".into()),
    }
}

/// Places `window` on the output that holds its centre (its corner when the centre is on
/// none).
fn place_located(window: &Located, layout: &[outputs::Output]) -> Result<Placement, String> {
    if !window.visible {
        return Err("the window is not on screen".into());
    }
    let (x, y, width, height) = window.rect;
    let holds = |output: &outputs::Output, (px, py): (f64, f64)| {
        px >= f64::from(output.x)
            && px < f64::from(output.x + output.width)
            && py >= f64::from(output.y)
            && py < f64::from(output.y + output.height)
    };
    let output = layout
        .iter()
        .find(|o| holds(o, (x + width / 2.0, y + height / 2.0)))
        .or_else(|| layout.iter().find(|o| holds(o, (x, y))))
        .ok_or("the window is on no output")?;
    Ok(Placement {
        output: output.name.clone(),
        origin: (x - f64::from(output.x), y - f64::from(output.y)),
        size: (width, height),
        extent: (f64::from(output.width), f64::from(output.height)),
    })
}

impl Started {
    /// What the EIS server offers: what the user granted, and where the pointer may go.
    async fn eis_config(&self) -> eis::Config {
        let pointer = self.granted & POINTER != 0;
        let regions = if pointer {
            match unblock(outputs::list).await {
                Ok(layout) => eis_regions(&layout, self.shared.as_deref()),
                Err(e) => {
                    log::warn!("cannot list the monitors, so there is no absolute pointer: {e}");
                    Vec::new()
                }
            }
        } else {
            Vec::new()
        };
        eis::Config {
            keyboard: self.granted & KEYBOARD != 0,
            pointer,
            regions,
        }
    }

    /// The compositor's current view of its windows, refreshed when older than
    /// [`SNAPSHOT_TTL`].
    async fn snapshot(&self, geometry: Geometry) -> std::io::Result<Arc<Snapshot>> {
        let cached = self
            .windows
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        if let Some(fresh) = cached.filter(|s| s.at.elapsed() < SNAPSHOT_TTL) {
            return Ok(fresh);
        }
        let fresh = Arc::new(unblock(move || geometry.fetch()).await?);
        *self.windows.lock().unwrap_or_else(|e| e.into_inner()) = Some(fresh.clone());
        Ok(fresh)
    }

    /// The position (`x`, `y`) of `stream`, mapped for the injector; an error saying why not.
    async fn map(&self, stream: u32, x: f64, y: f64) -> fdo::Result<Mapped> {
        let target = self
            .targets
            .get(&stream)
            .ok_or_else(|| fdo::Error::InvalidArgs(format!("{stream} is not a mappable stream")))?;
        let placement = match target {
            Target::Window { id, .. } => {
                let geometry =
                    Geometry::of(id, self.compositor).map_err(fdo::Error::NotSupported)?;
                let snapshot = self.snapshot(geometry).await.map_err(|e| {
                    fdo::Error::Failed(format!(
                        "cannot ask the compositor where the window is: {e}"
                    ))
                })?;
                Some(place_window(&snapshot, target).map_err(fdo::Error::Failed)?)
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
    let keyboard = if keyboard { KEYBOARD } else { 0 };
    let pointer = if pointer { POINTER } else { 0 };
    let devices = keyboard | pointer;
    // A failed probe (the Wayland socket not ready yet) reads as "none" and must not stick.
    if devices != 0 {
        return *DEVICES.get_or_init(|| devices);
    }
    devices
}

fn lock_eis(started: &Started) -> std::sync::MutexGuard<'_, Eis> {
    started.eis.lock().unwrap_or_else(|e| e.into_inner())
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

    /// The started remote-desktop session `session`.
    fn started_session(&self, session: &OwnedObjectPath) -> fdo::Result<Arc<Started>> {
        let sessions = lock(&self.sessions);
        sessions
            .get(session)
            .and_then(|state| state.remote.as_ref())
            .ok_or_else(|| {
                fdo::Error::Failed(format!("{session} is not a remote desktop session"))
            })?
            .started
            .clone()
            .ok_or_else(|| fdo::Error::Failed(format!("{session} is not started")))
    }

    /// The started session `session`, if it takes `Notify*` calls and the user granted it
    /// `device`.
    fn started(&self, session: &OwnedObjectPath, device: u32) -> fdo::Result<Arc<Started>> {
        let started = self.started_session(session)?;
        if !matches!(*lock_eis(&started), Eis::Idle) {
            return Err(fdo::Error::Failed(
                "Session is not allowed to call Notify methods: it uses EIS".into(),
            ));
        }
        if started.granted & device == 0 {
            return Err(fdo::Error::AccessDenied(
                "the user did not allow this kind of device".into(),
            ));
        }
        Ok(started)
    }

    /// [`Portal::started`] for a `Notify*` call that injects, once the calls made before it
    /// have. The turn is to be held until this one's input is injected too.
    async fn in_turn(
        &self,
        session: &OwnedObjectPath,
        device: u32,
    ) -> fdo::Result<(Arc<Started>, Turn)> {
        let started = self.started(session, device)?;
        // Nothing may be awaited before the place in the line is taken.
        let turn = started.turns.wait().await;
        Ok((started, turn))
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
        #[zbus(header)] header: Header<'_>,
        handle: OwnedObjectPath,
        session_handle: OwnedObjectPath,
        _app_id: String,
        _options: HashMap<String, OwnedVariant>,
    ) -> (u32, Results) {
        let sessions = self.sessions.clone();
        let connection_for_work = connection.clone();
        let work = async move {
            let state = State::new(Some(Remote::default()));
            let opened = open_session(
                &connection_for_work,
                &sessions,
                session_handle.clone(),
                state,
            )
            .await;
            if !opened {
                return request::failed();
            }
            frontend::owns(
                &connection_for_work,
                &header,
                &session_handle,
                frontend::Kind::Session,
            )
            .await;
            // The interface defines no keys for these results.
            (request::SUCCESS, Results::new())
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
        parent_window: String,
        options: HashMap<String, OwnedVariant>,
    ) -> (u32, Results) {
        let ui = self.ui.clone();
        let sessions = self.sessions.clone();
        let connection_for_work = connection.clone();
        let work = async move {
            let connection = connection_for_work;
            let (devices, select, persist_mode, restore, clipboard_requested) = {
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
                    remote.clipboard_requested,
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
                parent_window,
                select,
                devices,
                clipboard: clipboard_requested && clipboard::available().await,
                persist_mode,
                restore,
            };
            let Answer {
                sources,
                devices: granted,
                clipboard: clipboard_granted,
                persist_mode,
            } = match dialog::answered(decide(&ui, &connection, ask).await) {
                Ok(answer) => answer,
                Err(response) => return response,
            };

            let wanted = Devices {
                keyboard: granted & KEYBOARD != 0,
                pointer: granted & POINTER != 0,
            };
            let injector = match unblock(move || Injector::connect(wanted)).await {
                Ok(injector) => Dropping(Some(injector)),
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

            let clipboard = if clipboard_granted {
                clipboard::enable(&connection, &session_handle).await
            } else {
                None
            };

            let mut results = Results::new();
            results.insert("devices".into(), variant(granted));
            results.insert("clipboard_enabled".into(), variant(clipboard.is_some()));
            if select.is_some() {
                match streams_value(&streams) {
                    Ok(value) => {
                        results.insert("streams".into(), value);
                    }
                    Err(e) => {
                        log::warn!("cannot describe the streams: {e}");
                        closed_by_compositor(&connection, &sessions, &session_handle).await;
                        return request::failed();
                    }
                }
            }
            if persist_mode != 0 {
                match encode_restore(granted, clipboard_granted, &sources) {
                    Ok(data) => {
                        results.insert("persist_mode".into(), variant(persist_mode));
                        results.insert("restore_data".into(), data);
                    }
                    Err(e) => log::warn!("cannot remember the selection: {e}"),
                }
            }

            let started = Started {
                eis: Mutex::new(Eis::Idle),
                granted,
                injector: Arc::new(injector.take()),
                shared: select.map(|_| streams.iter().filter_map(Shared::of).collect()),
                targets: streams.iter().filter_map(Target::of).collect(),
                compositor: compositor::current(),
                windows: Mutex::new(None),
                turns: Turns::default(),
            };
            let mut locked = lock(&sessions);
            let Some(remote) = locked
                .get_mut(&session_handle)
                .and_then(|state| state.remote.as_mut())
            else {
                log::warn!("session {session_handle} closed while starting");
                return request::failed();
            };
            if remote.started.is_some() {
                log::warn!("session {session_handle} is already started");
                return request::failed();
            }
            remote.started = Some(Arc::new(started));
            remote.clipboard = clipboard;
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
        let (started, _turn) = self.in_turn(&session_handle, POINTER).await?;
        started.injector.pointer_motion(dx, dy);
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
        let (started, _turn) = self.in_turn(&session_handle, POINTER).await?;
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
        let (started, _turn) = self.in_turn(&session_handle, POINTER).await?;
        started.injector.button(button, state);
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
        let (started, _turn) = self.in_turn(&session_handle, POINTER).await?;
        started.injector.scroll(dx, dy, finish);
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
        let (started, _turn) = self.in_turn(&session_handle, POINTER).await?;
        started.injector.scroll_discrete(axis, steps);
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
        let (started, _turn) = self.in_turn(&session_handle, KEYBOARD).await?;
        started.injector.key(keycode, state);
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
        let (started, _turn) = self.in_turn(&session_handle, KEYBOARD).await?;
        started.injector.keysym(keysym as u32, state);
        Ok(())
    }

    #[zbus(name = "ConnectToEIS", out_args("fd"))]
    async fn connect_to_eis(
        &self,
        session_handle: OwnedObjectPath,
        _app_id: String,
        _options: HashMap<String, OwnedVariant>,
    ) -> fdo::Result<zbus::OwnedFd> {
        let started = self.started_session(&session_handle)?;
        {
            let mut eis = lock_eis(&started);
            if !matches!(*eis, Eis::Idle) {
                return Err(fdo::Error::Failed("Session is already connected".into()));
            }
            *eis = Eis::Connecting;
        }
        let config = started.eis_config().await;
        let injector = started.injector.clone();
        let served = unblock(move || eis::Server::start(config, injector)).await;
        let mut eis = lock_eis(&started);
        match served {
            Ok((server, fd)) => {
                *eis = Eis::Serving { _server: server };
                Ok(fd.into())
            }
            Err(e) => {
                *eis = Eis::Idle;
                Err(fdo::Error::Failed(format!("cannot serve EIS: {e}")))
            }
        }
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

/// An [`Injector`] that is torn down off the executor when dropped on an early return or when
/// the request is cancelled: dropping it joins its thread, which waits on the compositor.
struct Dropping(Option<Injector>);

impl Dropping {
    /// The injector, to keep it; nothing is torn down.
    fn take(mut self) -> Injector {
        self.0.take().expect("the injector is only taken once")
    }
}

impl Drop for Dropping {
    fn drop(&mut self) {
        if let Some(injector) = self.0.take() {
            std::thread::spawn(move || drop(injector));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::FutureExt;
    use serde_json::json;
    use wayland_client::protocol::wl_output::Transform;

    fn output(
        name: &str,
        (x, y): (i32, i32),
        (width, height): (i32, i32),
        scale: f64,
    ) -> outputs::Output {
        outputs::Output {
            name: name.into(),
            description: name.into(),
            x,
            y,
            width,
            height,
            physical_width: (f64::from(width) * scale).round() as i32,
            physical_height: (f64::from(height) * scale).round() as i32,
            integer_scale: scale.ceil() as i32,
            transform: Transform::Normal,
        }
    }

    fn laptop() -> Vec<outputs::Output> {
        vec![output("eDP-1", (0, 0), (1536, 864), 1.25)]
    }

    fn niri_snapshot(windows: Value) -> Snapshot {
        Snapshot {
            at: Instant::now(),
            outputs: laptop(),
            windows: Windows::Niri {
                windows,
                workspaces: json!([
                    {"id": 1, "output": "eDP-1", "is_active": true},
                    {"id": 2, "output": "eDP-1", "is_active": false},
                ]),
            },
        }
    }

    fn niri_window(id: u64, workspace: u64, tile_pos: Value) -> Value {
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

    fn niri_target(id: u64) -> Target {
        Target::Window {
            id: WindowId::Mutter(id),
            app_id: "term".into(),
            title: "work".into(),
        }
    }

    fn foreign_target(app_id: &str, title: &str) -> Target {
        Target::Window {
            id: WindowId::Foreign("identifier".into()),
            app_id: app_id.into(),
            title: title.into(),
        }
    }

    fn located(app_id: &str, title: &str, rect: (f64, f64, f64, f64), visible: bool) -> Located {
        Located {
            app_id: app_id.into(),
            title: title.into(),
            rect,
            visible,
        }
    }

    fn located_snapshot(windows: Vec<Located>, layout: Vec<outputs::Output>) -> Snapshot {
        Snapshot {
            at: Instant::now(),
            outputs: layout,
            windows: Windows::Located(windows),
        }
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
        let snapshot = niri_snapshot(json!([niri_window(7, 1, json!([100.0, 50.0]))]));
        let target = niri_target(7);
        let place = place_window(&snapshot, &target).expect("a floating window is placed");
        assert_eq!(
            place,
            Placement {
                output: "eDP-1".into(),
                origin: (102.0, 53.0),
                size: (800.0, 600.0),
                extent: (1536.0, 864.0),
            }
        );
        assert_eq!(
            map_absolute(&target, Some(&place), 10.0, 20.0),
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
        let snapshot = niri_snapshot(json!([niri_window(7, 1, json!([100.0, 50.0]))]));
        let target = niri_target(7);
        let place = place_window(&snapshot, &target).expect("placed");
        let mapped = map_absolute(&target, Some(&place), -30.0, 9000.0).expect("mapped");
        assert_eq!((mapped.x, mapped.y), (102.0, 653.0));
    }

    #[test]
    fn a_tiled_window_has_no_known_position() {
        let snapshot = niri_snapshot(json!([niri_window(7, 1, Value::Null)]));
        assert!(place_window(&snapshot, &niri_target(7)).is_err());
        assert_eq!(map_absolute(&niri_target(7), None, 1.0, 1.0), None);
    }

    #[test]
    fn a_window_off_screen_or_gone_is_not_placed() {
        let snapshot = niri_snapshot(json!([niri_window(7, 2, json!([0.0, 0.0]))]));
        assert!(
            place_window(&snapshot, &niri_target(7)).is_err(),
            "inactive workspace"
        );
        assert!(
            place_window(&snapshot, &niri_target(8)).is_err(),
            "unknown window"
        );
    }

    #[test]
    fn window_geometry_comes_from_the_ipc_that_knows_the_window() {
        let foreign = WindowId::Foreign("id".into());
        assert_eq!(
            Geometry::of(&WindowId::Mutter(3), Compositor::Niri),
            Ok(Geometry::Niri)
        );
        assert_eq!(Geometry::of(&foreign, Compositor::Sway), Ok(Geometry::Sway));
        assert_eq!(
            Geometry::of(&foreign, Compositor::Hyprland),
            Ok(Geometry::Hyprland)
        );
        let refused = Geometry::of(&foreign, Compositor::Other).expect_err("no IPC");
        assert!(refused.contains("another compositor"), "{refused}");
    }

    /// A tree shaped like sway's `GET_TREE`: an output holding a workspace with a tiled and a
    /// floating view, and a workspace that is not shown.
    fn sway_tree() -> Value {
        let view =
            |app_id: Value, class: Value, title: &str, rect: Value, inner: Value, visible: bool| {
                json!({
                    "type": "con", "name": title, "app_id": app_id, "rect": rect,
                    "window_rect": inner, "visible": visible, "nodes": [], "floating_nodes": [],
                    "window_properties": {"class": class},
                })
            };
        json!({
            "type": "root", "nodes": [
                {"type": "output", "name": "__i3", "rect": {"x": 0, "y": 0, "width": 0, "height": 0}, "nodes": []},
                {"type": "output", "name": "DP-1", "rect": {"x": 0, "y": 0, "width": 1920, "height": 1080}, "nodes": [
                    {"type": "workspace", "name": "1", "nodes": [
                        view(json!("foot"), Value::Null, "build",
                            json!({"x": 0, "y": 0, "width": 960, "height": 1080}),
                            json!({"x": 2, "y": 24, "width": 956, "height": 1054}), true),
                    ], "floating_nodes": [
                        {"type": "floating_con", "nodes": [], "floating_nodes": [],
                         "name": "Calculator", "app_id": null,
                         "window_properties": {"class": "Calc"},
                         "rect": {"x": 1000, "y": 100, "width": 400, "height": 300},
                         "window_rect": {"x": 0, "y": 0, "width": 400, "height": 300},
                         "visible": true},
                    ]},
                    {"type": "workspace", "name": "2", "nodes": [
                        view(json!("foot"), Value::Null, "hidden",
                            json!({"x": 0, "y": 0, "width": 960, "height": 1080}),
                            json!({"x": 0, "y": 0, "width": 960, "height": 1080}), false),
                    ], "floating_nodes": []},
                ]},
            ],
        })
    }

    #[test]
    fn sway_views_are_found_in_the_tree_with_their_window_rect() {
        let windows = sway_windows(&sway_tree());
        assert_eq!(
            windows,
            [
                located("foot", "build", (2.0, 24.0, 956.0, 1054.0), true),
                located("Calc", "Calculator", (1000.0, 100.0, 400.0, 300.0), true),
                located("foot", "hidden", (0.0, 0.0, 960.0, 1080.0), false),
            ]
        );
    }

    #[test]
    fn a_sway_window_is_placed_on_the_output_holding_it() {
        let layout = vec![
            output("DP-2", (0, 0), (1280, 720), 1.0),
            output("DP-1", (1280, 0), (1920, 1080), 1.0),
        ];
        let snapshot = located_snapshot(
            vec![located("foot", "build", (1300.0, 40.0, 900.0, 500.0), true)],
            layout,
        );
        let place = place_window(&snapshot, &foreign_target("foot", "build")).expect("placed");
        assert_eq!(
            place,
            Placement {
                output: "DP-1".into(),
                origin: (20.0, 40.0),
                size: (900.0, 500.0),
                extent: (1920.0, 1080.0),
            }
        );
    }

    #[test]
    fn a_window_straddling_two_outputs_belongs_to_the_one_with_its_centre() {
        let layout = vec![
            output("DP-2", (0, 0), (1280, 720), 1.0),
            output("DP-1", (1280, 0), (1920, 1080), 1.0),
        ];
        let window = located("foot", "t", (1200.0, 0.0, 400.0, 300.0), true);
        assert_eq!(
            place_located(&window, &layout).expect("placed").output,
            "DP-1"
        );
        let window = located("foot", "t", (1000.0, 0.0, 400.0, 300.0), true);
        assert_eq!(
            place_located(&window, &layout).expect("placed").output,
            "DP-2"
        );
    }

    #[test]
    fn a_hidden_window_or_one_off_every_output_is_not_placed() {
        let layout = laptop();
        let hidden = located("foot", "t", (0.0, 0.0, 100.0, 100.0), false);
        assert!(place_located(&hidden, &layout).is_err());
        let lost = located("foot", "t", (5000.0, 5000.0, 100.0, 100.0), true);
        assert!(place_located(&lost, &layout).is_err());
    }

    #[test]
    fn a_located_window_is_found_by_title_or_as_its_apps_only_one() {
        let windows = vec![
            located("foot", "build", (0.0, 0.0, 1.0, 1.0), true),
            located("foot", "notes", (0.0, 0.0, 2.0, 2.0), true),
            located("calc", "Calculator", (0.0, 0.0, 3.0, 3.0), true),
        ];
        assert_eq!(
            locate(&windows, "foot", "notes").expect("by title").rect.2,
            2.0
        );
        // The title changed, but the app has one window.
        assert_eq!(
            locate(&windows, "calc", "Calc 2")
                .expect("sole window")
                .rect
                .2,
            3.0
        );
        // Two windows of the app and none with this title: cannot tell.
        assert!(locate(&windows, "foot", "other").is_err());
        assert!(locate(&windows, "gone", "x").is_err());
        let twins = vec![
            located("foot", "same", (0.0, 0.0, 1.0, 1.0), true),
            located("foot", "same", (9.0, 9.0, 1.0, 1.0), true),
        ];
        assert!(locate(&twins, "foot", "same").is_err());
    }

    #[test]
    fn hyprland_clients_are_located_and_only_shown_workspaces_are_visible() {
        let clients = json!([
            {"mapped": true, "hidden": false, "at": [10, 20], "size": [800, 600],
             "workspace": {"id": 1, "name": "1"}, "class": "foot", "title": "build"},
            {"mapped": true, "hidden": false, "at": [0, 0], "size": [800, 600],
             "workspace": {"id": 2, "name": "2"}, "class": "foot", "title": "elsewhere"},
            {"mapped": true, "hidden": true, "at": [0, 0], "size": [800, 600],
             "workspace": {"id": 1, "name": "1"}, "class": "foot", "title": "minimised"},
            {"mapped": false, "hidden": false, "at": [0, 0], "size": [800, 600],
             "workspace": {"id": 1, "name": "1"}, "class": "foot", "title": "closing"},
            {"mapped": true, "at": [0, 0], "workspace": {"id": 1}, "class": "no-size"},
        ]);
        let monitors = json!([
            {"activeWorkspace": {"id": 1, "name": "1"}, "specialWorkspace": {"id": 0, "name": ""}},
        ]);

        let windows = hyprland_windows(&clients, &monitors);
        let seen: Vec<(&str, bool)> = windows
            .iter()
            .map(|w| (w.title.as_str(), w.visible))
            .collect();
        assert_eq!(
            seen,
            [
                ("build", true),
                ("elsewhere", false),
                ("minimised", false),
                ("closing", false)
            ]
        );
        assert_eq!(windows[0].rect, (10.0, 20.0, 800.0, 600.0));
    }

    fn layout() -> Vec<outputs::Output> {
        vec![
            output("eDP-1", (0, 100), (1536, 864), 1.25),
            output("DP-1", (-1920, 0), (1920, 1080), 1.0),
            output("HDMI-A-1", (0, 0), (0, 0), 1.0),
        ]
    }

    fn summary(regions: &[eis::Region]) -> Vec<(&str, u32, u32, u32, u32)> {
        regions
            .iter()
            .map(|r| (r.output.as_str(), r.x, r.y, r.width, r.height))
            .collect()
    }

    #[test]
    fn eis_regions_start_at_the_origin_and_skip_outputs_without_a_layout() {
        let regions = eis_regions(&layout(), None);
        assert_eq!(
            summary(&regions),
            [("DP-1", 0, 0, 1920, 1080), ("eDP-1", 1920, 100, 1536, 864)]
        );
        assert_eq!(regions[0].scale, 1.0);
        assert_eq!(regions[1].scale, 1.25);
        assert!(regions.iter().all(|r| r.mapping_id.is_none()));
    }

    #[test]
    fn a_session_with_a_cast_reaches_only_the_monitors_it_shares() {
        let shared = [
            Shared {
                connector: "eDP-1".into(),
                mapping_id: Some("stream-1".into()),
            },
            Shared {
                connector: "HDMI-A-1".into(),
                mapping_id: None,
            },
        ];
        let regions = eis_regions(&layout(), Some(&shared));
        assert_eq!(summary(&regions), [("eDP-1", 0, 0, 1536, 864)]);
        assert_eq!(regions[0].mapping_id.as_deref(), Some("stream-1"));
        assert!(eis_regions(&layout(), Some(&[])).is_empty());
    }

    #[test]
    fn eis_regions_without_monitors_are_empty() {
        assert!(eis_regions(&[], None).is_empty());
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

    /// The window of `$LIVE_APP` titled `$LIVE_TITLE` on the sway of `$SWAYSOCK`, which a
    /// test client opened.
    #[test]
    #[ignore = "needs sway with a window: LIVE_APP and LIVE_TITLE name it"]
    fn a_window_of_a_running_sway_is_placed_on_its_output() {
        let app = std::env::var("LIVE_APP").expect("LIVE_APP");
        let title = std::env::var("LIVE_TITLE").expect("LIVE_TITLE");
        let snapshot = Geometry::Sway.fetch().expect("sway answers");
        let place = place_window(&snapshot, &foreign_target(&app, &title)).expect("placed");
        println!("{place:?}");
        let output = snapshot
            .outputs
            .iter()
            .find(|o| o.name == place.output)
            .expect("an output");
        assert_eq!(
            place.extent,
            (f64::from(output.width), f64::from(output.height))
        );
        assert!(place.size.0 > 0.0 && place.size.1 > 0.0);
        assert!(place.origin.0 + place.size.0 <= place.extent.0 + 1.0);
        assert!(place.origin.1 + place.size.1 <= place.extent.1 + 1.0);
    }

    #[test]
    fn calls_are_let_through_in_the_order_they_came() {
        let turns = Turns::default();
        let mut first = Box::pin(turns.wait());
        let mut second = Box::pin(turns.wait());
        let mut third = Box::pin(turns.wait());
        // Polled last first: having nothing of its own to wait for does not let a call ahead.
        assert!((&mut third).now_or_never().is_none());
        assert!((&mut second).now_or_never().is_none());
        let turn = (&mut first).now_or_never().expect("nothing is ahead");
        assert!((&mut second).now_or_never().is_none(), "the first holds on");
        drop(turn);
        assert!((&mut third).now_or_never().is_none());
        let turn = (&mut second).now_or_never().expect("the second is next");
        drop(turn);
        assert!((&mut third).now_or_never().is_some());
    }
}
