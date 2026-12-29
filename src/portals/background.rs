//! `org.freedesktop.impl.portal.Background`: which apps are running and in which state, the
//! "running in the background" prompt, and the (deprecated) autostart file writer.
//!
//! The compositor's Introspect interface is no source for app states (niri's only implements
//! `GetWindows`, without focus and without change signals), so a monitor thread follows the
//! compositor's windows, keeps the current states and emits `RunningApplicationsChanged`
//! when they differ. Where the windows come from depends on the compositor, each reconnecting
//! when it restarts:
//!
//! - niri: its IPC event stream, which carries every window's app id, process and focus.
//! - Hyprland: `j/clients` and `j/activewindow` on its command socket, kept current by the
//!   `openwindow`, `closewindow` and `activewindowv2` events of its event socket.
//! - sway: `GET_TREE` (views anywhere in the tree, Xwayland ones by their class) kept current
//!   by `window` and `workspace` events.
//! - any other compositor, or one whose IPC cannot be reached: the
//!   `zwlr_foreign_toplevel_manager_v1` protocol, with each toplevel's app id and `activated`
//!   state. It has no process, so the Flatpak id below cannot be read there.
//!
//! The frontend looks each running Flatpak instance up by its Flatpak id, but a window's
//! Wayland app id is whatever the client sets (Helium, a Flatpak `net.imput.helium`, says
//! `helium`). A window from a sandboxed client is therefore reported under the Flatpak id
//! read from its process, like GNOME Shell does; otherwise its app would look windowless
//! and get the background prompt while on screen.
//!
//! The prompt is a dialog rather than a notification: a notification can be dismissed or
//! missed, and the frontend only prompts once per app, so the answer must be explicit.

use std::{
    collections::{HashMap, HashSet},
    io::{BufRead, BufReader, Write},
    os::unix::net::UnixStream,
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use gpui::{
    Context, FocusHandle, InteractiveElement, IntoElement, ParentElement, Render,
    StatefulInteractiveElement, Window,
};
use rust_i18n::t;
use serde_json::Value;
use wayland_client::{
    Connection as WlConnection, Dispatch, EventQueue, Proxy, QueueHandle, event_created_child,
    globals::{GlobalListContents, registry_queue_init},
    protocol::{wl_registry, wl_registry::WlRegistry},
};
use wayland_protocols_wlr::foreign_toplevel::v1::client::{
    zwlr_foreign_toplevel_handle_v1::{self, ZwlrForeignToplevelHandleV1},
    zwlr_foreign_toplevel_manager_v1::{self, ZwlrForeignToplevelManagerV1},
};
use zbus::{Connection, OwnedObjectPath, OwnedVariant, Variant, object_server::SignalEmitter};

use crate::{
    OBJECT_PATH,
    bridge::{Ui, unblock},
    compositor::{self, Compositor, hyprland, sway},
    desktop,
    dialog::{self, Cancel, Confirm, Reply},
    request::{self, Results},
    theme::Theme,
    widgets::{self, Kind},
};

/// `GetAppState` values.
const RUNNING: u32 = 1;
const ACTIVE: u32 = 2;

/// `NotifyBackground` results.
const FORBID: u32 = 0;
const ALLOW: u32 = 1;
const ALLOW_ONCE: u32 = 2;

type States = Arc<Mutex<HashMap<String, u32>>>;

pub struct Portal {
    ui: Ui,
    states: States,
    monitoring: AtomicBool,
    /// Handles with a Request object exported for a prompt.
    prompts: Mutex<HashSet<OwnedObjectPath>>,
}

impl Portal {
    pub fn new(ui: Ui) -> Self {
        Self {
            ui,
            states: States::default(),
            monitoring: AtomicBool::new(false),
            prompts: Mutex::default(),
        }
    }
}

#[zbus::interface(name = "org.freedesktop.impl.portal.Background")]
impl Portal {
    /// App id → state for every app with a window. Apps without one are simply absent, which
    /// the frontend reads as "background". The first call starts the monitor: it needs the
    /// connection to emit signals, and the frontend asks as soon as it starts watching.
    async fn get_app_state(
        &self,
        #[zbus(connection)] connection: &Connection,
    ) -> HashMap<String, OwnedVariant> {
        if !self.monitoring.swap(true, Ordering::SeqCst) {
            spawn_monitor(connection.clone(), self.states.clone());
        }
        let states = self.states.lock().unwrap_or_else(|e| e.into_inner());
        states
            .iter()
            .filter_map(|(id, state)| Some((id.clone(), Variant::from(*state).try_into().ok()?)))
            .collect()
    }

    #[zbus(out_args("response", "results"))]
    async fn notify_background(
        &self,
        #[zbus(connection)] connection: &Connection,
        handle: OwnedObjectPath,
        app_id: String,
        name: String,
    ) -> (u32, Results) {
        let ui = self.ui.clone();
        let work = async move {
            let icon = if app_id.is_empty() {
                None
            } else {
                unblock(move || desktop::app_info(&app_id).icon).await
            };
            let choice = dialog::show(
                &ui,
                dialog::Options::new(t!("background.window_title").into_owned(), 440.0, 210.0),
                move |reply, window, cx| Prompt::new(name, icon, reply, window, cx),
            )
            .await;
            // Dismissing the dialog changes nothing, like ignoring GNOME's notification.
            let result = match choice {
                Ok(choice) => choice.unwrap_or(ALLOW_ONCE),
                Err(e) => {
                    log::warn!("{e}");
                    return request::failed();
                }
            };
            let mut results = Results::new();
            results.insert(
                "result".into(),
                Variant::from(result).try_into().expect("a u32"),
            );
            (request::SUCCESS, results)
        };
        // The frontend's handle is per check, so apps found together share one. Only one
        // Request object fits there; the other prompts are shown without one.
        let first = self
            .prompts
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(handle.clone());
        if !first {
            return work.await;
        }
        let response = request::run(connection, handle.clone(), work).await;
        self.prompts
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&handle);
        response
    }

    async fn enable_autostart(
        &self,
        app_id: String,
        enable: bool,
        commandline: Vec<String>,
        flags: u32,
    ) -> bool {
        let result = unblock(move || {
            let path = autostart_path(&app_id)?;
            if enable {
                let name = desktop::app_info(&app_id).name;
                write_autostart(
                    &path,
                    &autostart_contents(&app_id, &name, &commandline, flags & 1 != 0),
                )
            } else {
                match std::fs::remove_file(&path) {
                    Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
                    _ => Ok(()),
                }
            }
        })
        .await;
        match result {
            Ok(()) => enable,
            Err(e) => {
                log::warn!("cannot change autostart: {e}");
                false
            }
        }
    }

    #[zbus(signal)]
    async fn running_applications_changed(emitter: &SignalEmitter<'_>) -> zbus::Result<()>;
}

// Autostart

fn autostart_path(app_id: &str) -> std::io::Result<PathBuf> {
    if app_id.is_empty() || app_id.contains('/') {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "autostart needs an app id",
        ));
    }
    let config = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))
        .ok_or_else(|| std::io::Error::other("no config directory"))?;
    Ok(config.join("autostart").join(format!("{app_id}.desktop")))
}

fn write_autostart(path: &std::path::Path, contents: &str) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::write(path, contents)
}

/// One `Exec` argument quoted per the Desktop Entry spec: arguments with reserved
/// characters go in double quotes, with `"`, `` ` ``, `$` and `\` backslash-escaped, and
/// `%` doubled so it is not read as a field code.
fn exec_quote(arg: &str) -> String {
    let arg = arg.replace('%', "%%");
    let reserved = " \t\n\"'\\><~|&;$*?#()`";
    if arg.is_empty() || arg.contains(|c| reserved.contains(c)) {
        let mut out = String::from("\"");
        for c in arg.chars() {
            if "\"`$\\".contains(c) {
                out.push('\\');
            }
            out.push(c);
        }
        out.push('"');
        out
    } else {
        arg
    }
}

/// A string value as stored in a desktop file: backslashes and control characters escaped.
fn escape_value(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for c in value.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c => out.push(c),
        }
    }
    out
}

/// The autostart entry, shaped like the frontend's own (`X-XDP-Autostart`), with `Exec` only
/// when a command line was given.
fn autostart_contents(
    app_id: &str,
    name: &str,
    commandline: &[String],
    dbus_activatable: bool,
) -> String {
    let mut out = String::from("[Desktop Entry]\nType=Application\n");
    out.push_str(&format!("Name={}\n", escape_value(name)));
    out.push_str(&format!("X-XDP-Autostart={}\n", escape_value(app_id)));
    if !commandline.is_empty() {
        let exec = commandline
            .iter()
            .map(|a| exec_quote(a))
            .collect::<Vec<_>>()
            .join(" ");
        out.push_str(&format!("Exec={}\n", escape_value(&exec)));
    }
    if dbus_activatable {
        out.push_str("DBusActivatable=true\n");
    }
    out
}

// App states

/// One window, as the compositor reports it.
#[derive(Default)]
struct AppWindow {
    /// The Wayland app id (the class of an Xwayland window).
    app_id: String,
    /// The Flatpak id of the client, read once when the window first shows up.
    flatpak_id: Option<String>,
    focused: bool,
}

impl AppWindow {
    /// The id the frontend matches against its Flatpak instances.
    fn app(&self) -> &str {
        self.flatpak_id.as_deref().unwrap_or(&self.app_id)
    }
}

/// AppWindow id → window. The ids are the compositor's own (niri's window id, Hyprland's window
/// address, sway's container id, the protocol object id of a foreign-toplevel handle) and
/// are unique while the window lives.
type Windows = HashMap<u64, AppWindow>;

fn app_states(windows: &Windows) -> HashMap<String, u32> {
    let mut states = HashMap::new();
    for window in windows.values().filter(|w| !w.app().is_empty()) {
        let state = states.entry(window.app().to_owned()).or_insert(RUNNING);
        if window.focused {
            *state = ACTIVE;
        }
    }
    states
}

/// The Flatpak id of process `pid`, from the `.flatpak-info` Flatpak puts at the root of
/// every sandbox: the file the frontend identifies sandboxed callers by.
fn flatpak_id(pid: i64) -> Option<String> {
    let info = std::fs::read_to_string(format!("/proc/{pid}/root/.flatpak-info")).ok()?;
    flatpak_info_name(&info)
}

/// `name` from the `[Application]` group of a `.flatpak-info` key file.
fn flatpak_info_name(info: &str) -> Option<String> {
    let mut in_application = false;
    for line in info.lines().map(str::trim) {
        if line.starts_with('[') {
            in_application = line == "[Application]";
        } else if in_application
            && let Some((key, value)) = line.split_once('=')
            && key.trim() == "name"
        {
            return Some(value.trim().to_owned()).filter(|name| !name.is_empty());
        }
    }
    None
}

/// The Flatpak id of window `id`. A window already in `known` keeps its own: a window's
/// client, and so its process, never changes.
fn window_flatpak_id(
    id: u64,
    pid: Option<i64>,
    known: &Windows,
    flatpak_id: &impl Fn(i64) -> Option<String>,
) -> Option<String> {
    match known.get(&id) {
        Some(window) => window.flatpak_id.clone(),
        None => pid.and_then(flatpak_id),
    }
}

/// Why following a window source stopped.
enum Ended {
    /// The source could not be reached or refused the subscription, so another may do.
    Unreachable(std::io::Error),
    /// The stream broke after it worked, as when the compositor restarts.
    Stream(std::io::Error),
}

impl From<std::io::Error> for Ended {
    fn from(error: std::io::Error) -> Self {
        Ended::Stream(error)
    }
}

/// Follows the window source of the running compositor for the life of the process,
/// reconnecting if it restarts. niri, Hyprland and sway are followed through their own IPC,
/// which also gives each window's process (for its Flatpak id); any other compositor, or
/// one whose IPC cannot be reached, through `zwlr_foreign_toplevel_manager_v1`.
fn spawn_monitor(connection: Connection, states: States) {
    std::thread::spawn(move || {
        let emitter = match SignalEmitter::new(&connection, OBJECT_PATH) {
            Ok(emitter) => emitter,
            Err(e) => {
                log::warn!("cannot emit RunningApplicationsChanged: {e}");
                return;
            }
        };
        loop {
            let compositor = compositor::current();
            let ipc = match compositor {
                Compositor::Niri => Some(follow_niri(&states, &emitter)),
                Compositor::Hyprland => Some(follow_hyprland(&states, &emitter)),
                Compositor::Sway => Some(follow_sway(&states, &emitter)),
                Compositor::Other => None,
            };
            let toplevels = match ipc {
                Some(Err(Ended::Unreachable(e))) => {
                    log::info!(
                        "{}'s IPC is unreachable ({e}): app states come from the foreign-toplevel protocol",
                        compositor.name()
                    );
                    true
                }
                Some(Err(Ended::Stream(e))) => {
                    log::debug!("{} window stream ended: {e}", compositor.name());
                    false
                }
                Some(Ok(())) => false,
                None => true,
            };
            if toplevels && let Err(e) = follow_toplevels(&states, &emitter) {
                log::debug!("foreign-toplevel stream ended: {e}");
            }
            publish(&states, HashMap::new(), &emitter);
            std::thread::sleep(Duration::from_secs(5));
        }
    });
}

/// Stores `new` and signals when it differs from what was published before.
fn publish(states: &States, new: HashMap<String, u32>, emitter: &SignalEmitter<'_>) {
    {
        let mut current = states.lock().unwrap_or_else(|e| e.into_inner());
        if *current == new {
            return;
        }
        *current = new;
    }
    if let Err(e) = futures::executor::block_on(Portal::running_applications_changed(emitter)) {
        log::warn!("cannot emit RunningApplicationsChanged: {e}");
    }
}

// niri

/// Parses one niri window.
fn window_entry(
    window: &Value,
    known: &Windows,
    flatpak_id: &impl Fn(i64) -> Option<String>,
) -> Option<(u64, AppWindow)> {
    let id = window.get("id")?.as_u64()?;
    let app_id = window
        .get("app_id")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let focused = window
        .get("is_focused")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let pid = window.get("pid").and_then(Value::as_i64);
    Some((
        id,
        AppWindow {
            app_id,
            flatpak_id: window_flatpak_id(id, pid, known, flatpak_id),
            focused,
        },
    ))
}

/// Applies one niri event to the window table.
fn apply_event(windows: &mut Windows, event: &Value, flatpak_id: &impl Fn(i64) -> Option<String>) {
    if let Some(all) = event
        .pointer("/WindowsChanged/windows")
        .and_then(Value::as_array)
    {
        let all = all
            .iter()
            .filter_map(|w| window_entry(w, windows, flatpak_id))
            .collect();
        *windows = all;
    } else if let Some((id, entry)) = event
        .pointer("/WindowOpenedOrChanged/window")
        .and_then(|w| window_entry(w, windows, flatpak_id))
    {
        if entry.focused {
            windows.values_mut().for_each(|w| w.focused = false);
        }
        windows.insert(id, entry);
    } else if let Some(id) = event.pointer("/WindowClosed/id").and_then(Value::as_u64) {
        windows.remove(&id);
    } else if let Some(change) = event.get("WindowFocusChanged") {
        let focus = change.get("id").and_then(Value::as_u64);
        for (id, window) in windows.iter_mut() {
            window.focused = Some(*id) == focus;
        }
    }
}

/// niri's event stream, past the reply to the request for it.
fn niri_events() -> Result<impl Iterator<Item = std::io::Result<String>>, Ended> {
    let socket = compositor::niri_socket()
        .ok_or_else(|| Ended::Unreachable(std::io::Error::other("NIRI_SOCKET is not set")))?;
    let mut stream = UnixStream::connect(socket).map_err(Ended::Unreachable)?;
    stream
        .write_all(b"\"EventStream\"\n")
        .map_err(Ended::Unreachable)?;
    let mut lines = BufReader::new(stream).lines();
    let reply = lines
        .next()
        .ok_or_else(|| Ended::Unreachable(std::io::Error::other("no reply")))?
        .map_err(Ended::Unreachable)?;
    if !reply.contains("Ok") {
        return Err(Ended::Unreachable(std::io::Error::other(format!(
            "niri refused the event stream: {reply}"
        ))));
    }
    Ok(lines)
}

fn follow_niri(states: &States, emitter: &SignalEmitter<'_>) -> Result<(), Ended> {
    let mut windows = Windows::new();
    for line in niri_events()? {
        let Ok(event) = serde_json::from_str::<Value>(&line?) else {
            continue;
        };
        apply_event(&mut windows, &event, &flatpak_id);
        publish(states, app_states(&windows), emitter);
    }
    Ok(())
}

// Hyprland

/// A Hyprland window address (`0x55d0c5a3f9a0`, or without the prefix in events) as a number.
fn hypr_address(address: &str) -> Option<u64> {
    u64::from_str_radix(address.trim().trim_start_matches("0x"), 16).ok()
}

/// The windows of `j/clients`. `active` is the answer of `j/activewindow`, which says which
/// window has the focus even when none does (`{}`); without it the most recently focused
/// window (`focusHistoryID` 0) counts, which can be stale but is the best there is.
fn hypr_windows(
    clients: &Value,
    active: Option<&Value>,
    known: &Windows,
    flatpak_id: &impl Fn(i64) -> Option<String>,
) -> Windows {
    let active = active.map(|a| {
        a.get("address")
            .and_then(Value::as_str)
            .and_then(hypr_address)
    });
    let mut windows = Windows::new();
    for client in clients.as_array().into_iter().flatten() {
        if client.get("mapped").and_then(Value::as_bool) == Some(false) {
            continue;
        }
        let Some(id) = client
            .get("address")
            .and_then(Value::as_str)
            .and_then(hypr_address)
        else {
            continue;
        };
        let focused = match active {
            Some(active) => active == Some(id),
            None => client.get("focusHistoryID").and_then(Value::as_i64) == Some(0),
        };
        let pid = client.get("pid").and_then(Value::as_i64);
        windows.insert(
            id,
            AppWindow {
                app_id: client
                    .get("class")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned(),
                flatpak_id: window_flatpak_id(id, pid, known, flatpak_id),
                focused,
            },
        );
    }
    windows
}

/// Applies one Hyprland event to the window table. Returns whether the table has to be read
/// again: `openwindow` carries neither the process nor a trustworthy focus, so the new
/// window is looked up in `j/clients`. Title changes (`windowtitlev2`) do not matter here.
fn hypr_apply(windows: &mut Windows, event: &str, data: &str) -> bool {
    match event {
        "openwindow" => return true,
        "closewindow" => {
            if let Some(id) = hypr_address(data) {
                windows.remove(&id);
            }
        }
        "activewindowv2" => {
            let focus = hypr_address(data);
            for (id, window) in windows.iter_mut() {
                window.focused = Some(*id) == focus;
            }
            // A window that takes the focus without being in the table was not yet mapped
            // when its `openwindow` was answered, so the table is stale.
            return focus.is_some_and(|id| !windows.contains_key(&id));
        }
        _ => {}
    }
    false
}

fn hypr_snapshot(known: &Windows) -> std::io::Result<Windows> {
    let clients = hyprland::request_json("j/clients")?;
    let active = hyprland::request_json("j/activewindow").ok();
    Ok(hypr_windows(&clients, active.as_ref(), known, &flatpak_id))
}

fn follow_hyprland(states: &States, emitter: &SignalEmitter<'_>) -> Result<(), Ended> {
    // Subscribed before the snapshot, so no window opens between the two unseen.
    let events = hyprland::events().map_err(Ended::Unreachable)?;
    let mut windows = hypr_snapshot(&Windows::new()).map_err(Ended::Unreachable)?;
    publish(states, app_states(&windows), emitter);
    for event in events {
        let (name, data) = event?;
        if hypr_apply(&mut windows, &name, &data) {
            windows = hypr_snapshot(&windows)?;
        }
        publish(states, app_states(&windows), emitter);
    }
    Ok(())
}

// sway

/// The windows in a sway tree: every node with a process that is not a container of others,
/// wherever it sits (tiled, floating, on the scratchpad).
fn sway_windows(
    tree: &Value,
    known: &Windows,
    flatpak_id: &impl Fn(i64) -> Option<String>,
) -> Windows {
    let mut windows = Windows::new();
    let mut pending = vec![tree];
    while let Some(node) = pending.pop() {
        for key in ["nodes", "floating_nodes"] {
            pending.extend(
                node.get(key)
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten(),
            );
        }
        if let Some((id, window)) = sway_window(node, known, flatpak_id) {
            windows.insert(id, window);
        }
    }
    windows
}

/// One sway view: its container id and window. Only views have a `pid`. A native Wayland
/// view has an `app_id`; an Xwayland one has none and its class in `window_properties`.
fn sway_window(
    node: &Value,
    known: &Windows,
    flatpak_id: &impl Fn(i64) -> Option<String>,
) -> Option<(u64, AppWindow)> {
    let pid = node.get("pid").and_then(Value::as_i64)?;
    let id = node.get("id").and_then(Value::as_u64)?;
    let app_id = node
        .get("app_id")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .or_else(|| {
            node.pointer("/window_properties/class")
                .and_then(Value::as_str)
        })
        .unwrap_or_default()
        .to_owned();
    Some((
        id,
        AppWindow {
            app_id,
            flatpak_id: window_flatpak_id(id, Some(pid), known, flatpak_id),
            focused: node.get("focused").and_then(Value::as_bool) == Some(true),
        },
    ))
}

/// Applies one sway `window` event: a view appearing, going away or taking the focus.
fn sway_window_event(
    windows: &mut Windows,
    event: &Value,
    flatpak_id: &impl Fn(i64) -> Option<String>,
) {
    let Some(container) = event.get("container") else {
        return;
    };
    let Some(id) = container.get("id").and_then(Value::as_u64) else {
        return;
    };
    match event.get("change").and_then(Value::as_str) {
        Some("new") => {
            if let Some((id, window)) = sway_window(container, windows, flatpak_id) {
                if window.focused {
                    windows.values_mut().for_each(|w| w.focused = false);
                }
                windows.insert(id, window);
            }
        }
        Some("close") => {
            windows.remove(&id);
        }
        Some("focus") => {
            for (window_id, window) in windows.iter_mut() {
                window.focused = *window_id == id;
            }
        }
        _ => {}
    }
}

/// Applies one sway `workspace` event. Focusing an empty workspace focuses no view and sway
/// sends no `window` event for it, so the previous window must lose the focus here.
fn sway_workspace_event(windows: &mut Windows, event: &Value) {
    if event.get("change").and_then(Value::as_str) != Some("focus") {
        return;
    }
    let empty = ["nodes", "floating_nodes"].iter().all(|key| {
        event
            .pointer(&format!("/current/{key}"))
            .and_then(Value::as_array)
            .is_some_and(Vec::is_empty)
    });
    if empty {
        windows.values_mut().for_each(|w| w.focused = false);
    }
}

fn follow_sway(states: &States, emitter: &SignalEmitter<'_>) -> Result<(), Ended> {
    // Subscribed before the tree is read, so no window opens between the two unseen. The
    // tree comes over a second connection, which a subscribed one must not interleave with.
    let mut events = sway::Ipc::connect().map_err(Ended::Unreachable)?;
    events
        .subscribe(&["window", "workspace", "shutdown"])
        .map_err(Ended::Unreachable)?;
    let tree = sway::Ipc::connect()
        .and_then(|mut ipc| ipc.request(sway::GET_TREE, ""))
        .map_err(Ended::Unreachable)?;
    let mut windows = sway_windows(&tree, &Windows::new(), &flatpak_id);
    publish(states, app_states(&windows), emitter);
    loop {
        let (kind, event) = events.event()?;
        match kind {
            sway::EVENT_WINDOW => sway_window_event(&mut windows, &event, &flatpak_id),
            sway::EVENT_WORKSPACE => sway_workspace_event(&mut windows, &event),
            sway::EVENT_SHUTDOWN => return Ok(()),
            _ => continue,
        }
        publish(states, app_states(&windows), emitter);
    }
}

// Foreign toplevels

/// The toplevels `zwlr_foreign_toplevel_manager_v1` announced. A handle's properties
/// arrive one event at a time and only count at its `done`, so the window a client sees is
/// kept apart from the one being updated. No process comes with a handle, so a window's
/// Flatpak id is unknown and its app id is used as it is.
#[derive(Default)]
struct Toplevels {
    /// Handles with their pending, not yet committed, properties.
    pending: Windows,
    /// Handles as of their last `done`.
    windows: Windows,
    /// The compositor ended the manager.
    finished: bool,
}

impl Toplevels {
    fn app_id(&mut self, id: u64, app_id: String) {
        self.pending.entry(id).or_default().app_id = app_id;
    }

    fn state(&mut self, id: u64, activated: bool) {
        self.pending.entry(id).or_default().focused = activated;
    }

    /// Commits the pending properties of handle `id`.
    fn done(&mut self, id: u64) {
        if let Some(window) = self.pending.get(&id) {
            self.windows.insert(
                id,
                AppWindow {
                    app_id: window.app_id.clone(),
                    flatpak_id: None,
                    focused: window.focused,
                },
            );
        }
    }

    fn closed(&mut self, id: u64) {
        self.pending.remove(&id);
        self.windows.remove(&id);
    }
}

/// Whether the `state` array of a handle (native-endian `u32`s) holds `activated`.
fn is_activated(state: &[u8]) -> bool {
    state
        .as_chunks::<4>()
        .0
        .iter()
        .map(|c| u32::from_ne_bytes(*c))
        .any(|s| s == zwlr_foreign_toplevel_handle_v1::State::Activated as u32)
}

fn handle_id(handle: &ZwlrForeignToplevelHandleV1) -> u64 {
    u64::from(handle.id().protocol_id())
}

impl Dispatch<WlRegistry, GlobalListContents> for Toplevels {
    fn event(
        _: &mut Self,
        _: &WlRegistry,
        _: wl_registry::Event,
        _: &GlobalListContents,
        _: &WlConnection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<ZwlrForeignToplevelManagerV1, ()> for Toplevels {
    fn event(
        state: &mut Self,
        _: &ZwlrForeignToplevelManagerV1,
        event: zwlr_foreign_toplevel_manager_v1::Event,
        _: &(),
        _: &WlConnection,
        _: &QueueHandle<Self>,
    ) {
        if let zwlr_foreign_toplevel_manager_v1::Event::Finished = event {
            state.finished = true;
        }
    }

    event_created_child!(Toplevels, ZwlrForeignToplevelManagerV1, [
        zwlr_foreign_toplevel_manager_v1::EVT_TOPLEVEL_OPCODE => (ZwlrForeignToplevelHandleV1, ())
    ]);
}

impl Dispatch<ZwlrForeignToplevelHandleV1, ()> for Toplevels {
    fn event(
        state: &mut Self,
        handle: &ZwlrForeignToplevelHandleV1,
        event: zwlr_foreign_toplevel_handle_v1::Event,
        _: &(),
        _: &WlConnection,
        _: &QueueHandle<Self>,
    ) {
        use zwlr_foreign_toplevel_handle_v1::Event;
        let id = handle_id(handle);
        match event {
            Event::AppId { app_id } => state.app_id(id, app_id),
            Event::State { state: flags } => state.state(id, is_activated(&flags)),
            Event::Done => state.done(id),
            Event::Closed => {
                state.closed(id);
                handle.destroy();
            }
            _ => {}
        }
    }
}

/// A connection to the compositor's toplevel list, with its own Wayland connection.
struct ToplevelMonitor {
    queue: EventQueue<Toplevels>,
    toplevels: Toplevels,
    /// Keeps the manager, and so the subscription, alive.
    _manager: ZwlrForeignToplevelManagerV1,
}

impl ToplevelMonitor {
    /// Binds the manager and reads the toplevels that already exist.
    fn connect() -> std::io::Result<Self> {
        let connection = WlConnection::connect_to_env().map_err(std::io::Error::other)?;
        let (globals, mut queue) =
            registry_queue_init::<Toplevels>(&connection).map_err(std::io::Error::other)?;
        let manager = globals
            .bind::<ZwlrForeignToplevelManagerV1, _, _>(&queue.handle(), 1..=3, ())
            .map_err(|e| {
                std::io::Error::other(format!(
                    "the compositor has no zwlr_foreign_toplevel_manager_v1: {e}"
                ))
            })?;
        let mut toplevels = Toplevels::default();
        queue
            .roundtrip(&mut toplevels)
            .map_err(std::io::Error::other)?;
        Ok(Self {
            queue,
            toplevels,
            _manager: manager,
        })
    }

    fn states(&self) -> HashMap<String, u32> {
        app_states(&self.toplevels.windows)
    }

    /// Blocks for the next batch of events and applies it.
    fn dispatch(&mut self) -> std::io::Result<()> {
        self.queue
            .blocking_dispatch(&mut self.toplevels)
            .map_err(std::io::Error::other)?;
        if self.toplevels.finished {
            return Err(std::io::Error::other(
                "the compositor ended the toplevel list",
            ));
        }
        Ok(())
    }
}

fn follow_toplevels(states: &States, emitter: &SignalEmitter<'_>) -> std::io::Result<()> {
    let mut monitor = ToplevelMonitor::connect()?;
    loop {
        publish(states, monitor.states(), emitter);
        monitor.dispatch()?;
    }
}

// The prompt

struct Prompt {
    focus: FocusHandle,
    name: String,
    icon: Option<PathBuf>,
    reply: Reply<u32>,
}

impl Prompt {
    fn new(
        name: String,
        icon: Option<PathBuf>,
        reply: Reply<u32>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let focus = cx.focus_handle();
        window.focus(&focus, cx);
        Self {
            focus,
            name,
            icon,
            reply,
        }
    }
}

impl Render for Prompt {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = Theme::get(cx);
        let icon = widgets::app_icon(self.icon.clone(), &self.name, 40.0, &t);
        let title = if self.name.is_empty() {
            t!("background.title_unnamed").into_owned()
        } else {
            t!("background.title", name = self.name).into_owned()
        };
        dialog::root(&self.focus, &t)
            .on_action(cx.listener(|this, _: &Cancel, window, _| this.reply.cancel(window)))
            .on_action(
                cx.listener(|this, _: &Confirm, window, _| this.reply.send(ALLOW_ONCE, window)),
            )
            .child(
                // A clamped window must still show the buttons: the text scrolls instead.
                dialog::body()
                    .id("background-body")
                    .overflow_y_scroll()
                    .child(dialog::header(
                        Some(icon),
                        title,
                        Some(t!("background.subtitle").into_owned().into()),
                        &t,
                    )),
            )
            .child(
                dialog::footer(&t)
                    .child(
                        widgets::button(
                            "quit",
                            t!("background.quit").into_owned(),
                            Kind::Danger,
                            false,
                            &t,
                        )
                        .on_click(
                            cx.listener(|this, _, window, _| this.reply.send(FORBID, window)),
                        ),
                    )
                    .child(
                        widgets::button(
                            "once",
                            t!("background.allow_once").into_owned(),
                            Kind::Secondary,
                            false,
                            &t,
                        )
                        .on_click(
                            cx.listener(|this, _, window, _| this.reply.send(ALLOW_ONCE, window)),
                        ),
                    )
                    .child(
                        widgets::button(
                            "allow",
                            t!("background.allow_always").into_owned(),
                            Kind::Primary,
                            false,
                            &t,
                        )
                        .on_click(cx.listener(|this, _, window, _| this.reply.send(ALLOW, window))),
                    ),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exec_arguments_are_quoted() {
        assert_eq!(exec_quote("app"), "app");
        assert_eq!(exec_quote("a b"), "\"a b\"");
        assert_eq!(exec_quote("50%"), "50%%");
        assert_eq!(exec_quote("say \"hi\" $x"), "\"say \\\"hi\\\" \\$x\"");
        assert_eq!(exec_quote(""), "\"\"");
    }

    #[test]
    fn autostart_entry_escapes_for_the_desktop_file() {
        let cmd = vec![
            "/usr/bin/app".to_owned(),
            "a b".to_owned(),
            "x\\y".to_owned(),
        ];
        let entry = autostart_contents("org.example.Test", "Test", &cmd, true);
        assert!(entry.contains("Exec=/usr/bin/app \"a b\" \"x\\\\\\\\y\"\n"));
        assert!(entry.contains("X-XDP-Autostart=org.example.Test\n"));
        assert!(entry.contains("DBusActivatable=true\n"));
        assert!(!autostart_contents("a.b", "A", &[], false).contains("Exec="));
    }

    fn ev(s: &str) -> Value {
        serde_json::from_str(s).expect("json")
    }

    #[test]
    fn focused_window_makes_its_app_active() {
        let mut windows = Windows::new();
        let unsandboxed = |_| None;
        apply_event(
            &mut windows,
            &ev(r#"{"WindowsChanged":{"windows":[
                {"id":1,"app_id":"a","is_focused":false},
                {"id":2,"app_id":"a","is_focused":false},
                {"id":3,"app_id":"b","is_focused":true},
                {"id":4,"app_id":null,"is_focused":false}]}}"#),
            &unsandboxed,
        );
        let states = app_states(&windows);
        assert_eq!(
            (states["a"], states["b"], states.len()),
            (RUNNING, ACTIVE, 2)
        );
        apply_event(
            &mut windows,
            &ev(r#"{"WindowFocusChanged":{"id":2}}"#),
            &unsandboxed,
        );
        let states = app_states(&windows);
        assert_eq!((states["a"], states["b"]), (ACTIVE, RUNNING));
        apply_event(
            &mut windows,
            &ev(r#"{"WindowClosed":{"id":3}}"#),
            &unsandboxed,
        );
        apply_event(
            &mut windows,
            &ev(r#"{"WindowFocusChanged":{"id":null}}"#),
            &unsandboxed,
        );
        assert_eq!(app_states(&windows).get("b"), None);
        assert_eq!(app_states(&windows)["a"], RUNNING);
    }

    #[test]
    fn sandboxed_window_counts_under_its_flatpak_id() {
        let mut windows = Windows::new();
        let flatpak_id = |pid| (pid == 10).then(|| "net.imput.helium".to_owned());
        apply_event(
            &mut windows,
            &ev(r#"{"WindowsChanged":{"windows":[
                {"id":1,"app_id":"helium","pid":10,"is_focused":false},
                {"id":2,"app_id":"foot","pid":20,"is_focused":true}]}}"#),
            &flatpak_id,
        );
        let states = app_states(&windows);
        assert_eq!(
            (states["net.imput.helium"], states["foot"], states.len()),
            (RUNNING, ACTIVE, 2)
        );
        apply_event(
            &mut windows,
            &ev(r#"{"WindowOpenedOrChanged":{"window":
                {"id":1,"app_id":"helium","pid":10,"is_focused":true}}}"#),
            &flatpak_id,
        );
        assert_eq!(app_states(&windows)["net.imput.helium"], ACTIVE);
    }

    #[test]
    fn flatpak_info_name_reads_the_application_group() {
        let info =
            "[Instance]\nname=wrong\n\n[Application]\nruntime=runtime/x\nname = net.imput.helium\n";
        assert_eq!(flatpak_info_name(info).as_deref(), Some("net.imput.helium"));
        assert_eq!(
            flatpak_info_name("[Runtime]\nname=org.freedesktop.Platform\n"),
            None
        );
    }

    const HYPR_CLIENTS: &str = r#"[
        {"address":"0x55d0c5a3f9a0","mapped":true,"hidden":false,"class":"foot","title":"~","pid":100,"focusHistoryID":1},
        {"address":"0x55d0c5a40110","mapped":true,"hidden":false,"class":"helium","title":"Start","pid":10,"focusHistoryID":0},
        {"address":"0x55d0c5a41220","mapped":true,"hidden":false,"class":"foot","title":"htop","pid":101,"focusHistoryID":2},
        {"address":"0x55d0c5a42330","mapped":false,"hidden":false,"class":"ghost","title":"","pid":102,"focusHistoryID":-1}
    ]"#;

    #[test]
    fn hyprland_clients_become_app_states() {
        let flatpak_id = |pid| (pid == 10).then(|| "net.imput.helium".to_owned());
        let clients = ev(HYPR_CLIENTS);
        // The compositor says nothing is focused: no app is active, whatever the history says.
        let none = hypr_windows(&clients, Some(&ev("{}")), &Windows::new(), &flatpak_id);
        let states = app_states(&none);
        assert_eq!(
            (states["foot"], states["net.imput.helium"], states.len()),
            (RUNNING, RUNNING, 2)
        );
        // Without the active window the focus history decides.
        let history = hypr_windows(&clients, None, &Windows::new(), &flatpak_id);
        let states = app_states(&history);
        assert_eq!(
            (states["foot"], states["net.imput.helium"]),
            (RUNNING, ACTIVE)
        );
        let active = ev(r#"{"address":"0x55d0c5a41220","class":"foot"}"#);
        let focused = hypr_windows(&clients, Some(&active), &Windows::new(), &flatpak_id);
        let states = app_states(&focused);
        assert_eq!(
            (states["foot"], states["net.imput.helium"]),
            (ACTIVE, RUNNING)
        );
    }

    #[test]
    fn hyprland_events_keep_the_table_current() {
        let mut windows =
            hypr_windows(&ev(HYPR_CLIENTS), Some(&ev("{}")), &Windows::new(), &|_| {
                None
            });
        // Event addresses come without the `0x` prefix.
        assert!(!hypr_apply(&mut windows, "activewindowv2", "55d0c5a40110"));
        let states = app_states(&windows);
        assert_eq!((states["helium"], states["foot"]), (ACTIVE, RUNNING));
        assert!(!hypr_apply(
            &mut windows,
            "windowtitlev2",
            "55d0c5a40110,Other"
        ));
        assert!(!hypr_apply(&mut windows, "closewindow", "55d0c5a40110"));
        assert_eq!(app_states(&windows).get("helium"), None);
        assert!(!hypr_apply(&mut windows, "activewindowv2", ""));
        assert_eq!(app_states(&windows)["foot"], RUNNING);
        assert!(hypr_apply(
            &mut windows,
            "openwindow",
            "55d0c5a43440,2,kitty,kitty"
        ));
        // Focus on a window the table lacks (its `openwindow` came before it was mapped).
        assert!(hypr_apply(&mut windows, "activewindowv2", "55d0c5a43440"));
        assert!(!hypr_apply(&mut windows, "activewindowv2", "55d0c5a3f9a0"));
    }

    #[test]
    fn hyprland_resync_keeps_known_flatpak_ids() {
        let first = |pid| (pid == 10).then(|| "net.imput.helium".to_owned());
        let windows = hypr_windows(&ev(HYPR_CLIENTS), None, &Windows::new(), &first);
        // The process is gone from /proc by the time of the next lookup.
        let again = hypr_windows(&ev(HYPR_CLIENTS), None, &windows, &|_| None);
        assert!(app_states(&again).contains_key("net.imput.helium"));
    }

    const SWAY_TREE: &str = r#"{
      "id":1,"type":"root","name":"root","nodes":[
        {"id":2,"type":"output","name":"__i3","nodes":[
          {"id":3,"type":"workspace","name":"__i3_scratch","nodes":[],"floating_nodes":[
            {"id":40,"type":"floating_con","pid":400,"app_id":"scratchpad-term","focused":false,
             "nodes":[],"floating_nodes":[]}]}]},
        {"id":4,"type":"output","name":"eDP-1","nodes":[
          {"id":5,"type":"workspace","name":"1","focused":false,"nodes":[
            {"id":6,"type":"con","layout":"splith","focused":false,"nodes":[
              {"id":7,"type":"con","pid":70,"app_id":"foot","focused":false,"nodes":[],"floating_nodes":[]},
              {"id":8,"type":"con","pid":10,"app_id":"helium","focused":true,"nodes":[],"floating_nodes":[]}
            ],"floating_nodes":[]}],
           "floating_nodes":[
            {"id":9,"type":"floating_con","pid":90,"app_id":null,"focused":false,
             "window_properties":{"class":"Steam","instance":"steam"},"nodes":[],"floating_nodes":[]}]},
          {"id":10,"type":"workspace","name":"2","focused":false,"nodes":[],"floating_nodes":[]}
        ],"floating_nodes":[]}
      ],"floating_nodes":[]}"#;

    #[test]
    fn sway_tree_yields_views_everywhere() {
        let flatpak_id = |pid| (pid == 10).then(|| "net.imput.helium".to_owned());
        let windows = sway_windows(&ev(SWAY_TREE), &Windows::new(), &flatpak_id);
        let states = app_states(&windows);
        assert_eq!(windows.len(), 4);
        assert_eq!(
            (
                states["foot"],
                states["net.imput.helium"],
                states["Steam"],
                states["scratchpad-term"],
                states.len()
            ),
            (RUNNING, ACTIVE, RUNNING, RUNNING, 4)
        );
    }

    #[test]
    fn sway_window_events_follow_the_windows() {
        let mut windows = sway_windows(&ev(SWAY_TREE), &Windows::new(), &|_| None);
        let unsandboxed = |_: i64| None;
        sway_window_event(
            &mut windows,
            &ev(r#"{"change":"new","container":
                {"id":11,"type":"con","pid":110,"app_id":"kitty","focused":true,"nodes":[]}}"#),
            &unsandboxed,
        );
        let states = app_states(&windows);
        assert_eq!((states["kitty"], states["helium"]), (ACTIVE, RUNNING));
        sway_window_event(
            &mut windows,
            &ev(r#"{"change":"focus","container":{"id":7,"type":"con","pid":70,"app_id":"foot"}}"#),
            &unsandboxed,
        );
        let states = app_states(&windows);
        assert_eq!((states["foot"], states["kitty"]), (ACTIVE, RUNNING));
        sway_window_event(
            &mut windows,
            &ev(r#"{"change":"title","container":{"id":7,"type":"con","pid":70,"app_id":"foot"}}"#),
            &unsandboxed,
        );
        assert_eq!(app_states(&windows)["foot"], ACTIVE);
        sway_window_event(
            &mut windows,
            &ev(r#"{"change":"close","container":{"id":7,"type":"con","pid":70,"app_id":"foot"}}"#),
            &unsandboxed,
        );
        assert_eq!(app_states(&windows).get("foot"), None);
        sway_window_event(
            &mut windows,
            &ev(
                r#"{"change":"focus","container":{"id":11,"type":"con","pid":110,"app_id":"kitty"}}"#,
            ),
            &unsandboxed,
        );
        // Focus moves to an empty workspace: no view is focused any more.
        sway_workspace_event(
            &mut windows,
            &ev(r#"{"change":"init","current":{"id":10,"nodes":[],"floating_nodes":[]}}"#),
        );
        assert_eq!(app_states(&windows)["kitty"], ACTIVE);
        sway_workspace_event(
            &mut windows,
            &ev(r#"{"change":"focus","current":{"id":10,"nodes":[],"floating_nodes":[]}}"#),
        );
        assert_eq!(app_states(&windows)["kitty"], RUNNING);
        sway_workspace_event(
            &mut windows,
            &ev(r#"{"change":"focus","current":{"id":5,"nodes":[{"id":6}],"floating_nodes":[]}}"#),
        );
        assert_eq!(app_states(&windows)["kitty"], RUNNING);
    }

    #[test]
    fn toplevels_count_only_once_done() {
        let mut toplevels = Toplevels::default();
        toplevels.app_id(1, "foot".to_owned());
        toplevels.state(1, false);
        assert!(app_states(&toplevels.windows).is_empty());
        toplevels.done(1);
        toplevels.app_id(2, "firefox".to_owned());
        toplevels.state(2, true);
        toplevels.done(2);
        let states = app_states(&toplevels.windows);
        assert_eq!((states["foot"], states["firefox"]), (RUNNING, ACTIVE));
        // Properties change before `done`: the committed window is unchanged until then.
        toplevels.state(1, true);
        toplevels.state(2, false);
        let states = app_states(&toplevels.windows);
        assert_eq!((states["foot"], states["firefox"]), (RUNNING, ACTIVE));
        toplevels.done(1);
        toplevels.done(2);
        let states = app_states(&toplevels.windows);
        assert_eq!((states["foot"], states["firefox"]), (ACTIVE, RUNNING));
        toplevels.closed(1);
        assert_eq!(app_states(&toplevels.windows).get("foot"), None);
        assert!(!toplevels.pending.contains_key(&1));
    }

    #[test]
    fn activated_is_found_in_the_state_array() {
        use zwlr_foreign_toplevel_handle_v1::State;
        let array = |states: &[State]| -> Vec<u8> {
            states
                .iter()
                .flat_map(|s| (*s as u32).to_ne_bytes())
                .collect()
        };
        assert!(is_activated(&array(&[State::Maximized, State::Activated])));
        assert!(!is_activated(&array(&[State::Maximized, State::Minimized])));
        assert!(!is_activated(&[]));
    }

    /// Needs a running niri: its event stream reports the open windows.
    #[test]
    #[ignore = "needs a niri session"]
    fn niri_event_stream_reports_the_windows() {
        let Ok(events) = niri_events() else {
            panic!("niri's event stream is unreachable");
        };
        let mut windows = Windows::new();
        for line in events.take(100) {
            let event = ev(&line.expect("line"));
            apply_event(&mut windows, &event, &flatpak_id);
            if event.pointer("/WindowsChanged").is_some() {
                break;
            }
        }
        println!("niri app states: {:?}", app_states(&windows));
    }

    /// Needs a compositor with `zwlr_foreign_toplevel_manager_v1` (niri has it).
    #[test]
    #[ignore = "needs a Wayland session with wlr-foreign-toplevel"]
    fn foreign_toplevels_list_the_running_apps() {
        let monitor = ToplevelMonitor::connect().expect("connect");
        println!("toplevel app states: {:?}", monitor.states());
    }
}
