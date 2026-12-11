//! `org.freedesktop.impl.portal.Background`: which apps are running and in which state, the
//! "running in the background" prompt, and the (deprecated) autostart file writer.
//!
//! niri's `org.gnome.Shell.Introspect` only implements `GetWindows`, without focus and
//! without change signals for focus, so app states come from niri's own IPC event stream:
//! it carries every window's app id and focus, and pushes each change. A monitor thread
//! keeps the current states and emits `RunningApplicationsChanged` when they differ.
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
    collections::HashMap,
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
    StatefulInteractiveElement, Styled, Window, div,
};
use rust_i18n::t;
use serde_json::Value;
use zbus::{Connection, OwnedObjectPath, OwnedVariant, Variant, object_server::SignalEmitter};

use crate::{
    OBJECT_PATH,
    bridge::{Ui, unblock},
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
}

impl Portal {
    pub fn new(ui: Ui) -> Self {
        Self {
            ui,
            states: States::default(),
            monitoring: AtomicBool::new(false),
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
            let result = choice.unwrap_or(ALLOW_ONCE);
            let mut results = Results::new();
            results.insert(
                "result".into(),
                Variant::from(result).try_into().expect("a u32"),
            );
            (request::SUCCESS, results)
        };
        request::run(connection, handle, work).await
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

// App states from niri

/// One window, as niri reports it.
struct NiriWindow {
    /// The Wayland app id.
    app_id: String,
    /// The Flatpak id of the client, read once when the window first shows up.
    flatpak_id: Option<String>,
    focused: bool,
}

impl NiriWindow {
    /// The id the frontend matches against its Flatpak instances.
    fn app(&self) -> &str {
        self.flatpak_id.as_deref().unwrap_or(&self.app_id)
    }
}

/// Window id → window. Ids are unique for the life of a niri session.
type Windows = HashMap<u64, NiriWindow>;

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

/// Parses one niri window. A window already in `known` keeps its Flatpak id: a window's
/// client, and so its process, never changes.
fn window_entry(
    window: &Value,
    known: &Windows,
    flatpak_id: &impl Fn(i64) -> Option<String>,
) -> Option<(u64, NiriWindow)> {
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
    let flatpak_id = match known.get(&id) {
        Some(window) => window.flatpak_id.clone(),
        None => window
            .get("pid")
            .and_then(Value::as_i64)
            .and_then(flatpak_id),
    };
    Some((
        id,
        NiriWindow {
            app_id,
            flatpak_id,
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

/// Follows niri's event stream for the life of the process, reconnecting if niri restarts.
fn spawn_monitor(connection: Connection, states: States) {
    let Some(socket) = std::env::var_os("NIRI_SOCKET") else {
        log::info!("NIRI_SOCKET is not set: app states stay empty");
        return;
    };
    std::thread::spawn(move || {
        let emitter = match SignalEmitter::new(&connection, OBJECT_PATH) {
            Ok(emitter) => emitter,
            Err(e) => {
                log::warn!("cannot emit RunningApplicationsChanged: {e}");
                return;
            }
        };
        loop {
            if let Err(e) = follow(&socket, &states, &emitter) {
                log::debug!("niri event stream ended: {e}");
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

fn follow(
    socket: &std::ffi::OsStr,
    states: &States,
    emitter: &SignalEmitter<'_>,
) -> std::io::Result<()> {
    let mut stream = UnixStream::connect(socket)?;
    stream.write_all(b"\"EventStream\"\n")?;
    let mut lines = BufReader::new(stream).lines();
    let reply = lines
        .next()
        .ok_or_else(|| std::io::Error::other("no reply"))??;
    if !reply.contains("Ok") {
        return Err(std::io::Error::other(format!(
            "niri refused the event stream: {reply}"
        )));
    }
    let mut windows = Windows::new();
    for line in lines {
        let Ok(event) = serde_json::from_str::<Value>(&line?) else {
            continue;
        };
        apply_event(&mut windows, &event, &flatpak_id);
        publish(states, app_states(&windows), emitter);
    }
    Ok(())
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
            .child(dialog::header(
                Some(icon),
                title,
                Some(t!("background.subtitle").into_owned().into()),
                &t,
            ))
            .child(div().flex_1())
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
}
