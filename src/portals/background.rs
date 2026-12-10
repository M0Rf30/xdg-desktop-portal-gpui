//! `org.freedesktop.impl.portal.Background`: which apps are running and in which state, the
//! "running in the background" prompt, and the (deprecated) autostart file writer.
//!
//! niri's `org.gnome.Shell.Introspect` only implements `GetWindows`, without focus and
//! without change signals for focus, so app states come from niri's own IPC event stream:
//! it carries every window's app id and focus, and pushes each change. A monitor thread
//! keeps the current states and emits `RunningApplicationsChanged` when they differ.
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
    request::{self, Response, Results},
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

    async fn notify_background(
        &self,
        #[zbus(connection)] connection: &Connection,
        handle: OwnedObjectPath,
        app_id: String,
        name: String,
    ) -> Response {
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

/// Window id → (app id, focused), as niri reports them.
type Windows = HashMap<u64, (String, bool)>;

fn app_states(windows: &Windows) -> HashMap<String, u32> {
    let mut states = HashMap::new();
    for (app, focused) in windows.values().filter(|(app, _)| !app.is_empty()) {
        let state = states.entry(app.clone()).or_insert(RUNNING);
        if *focused {
            *state = ACTIVE;
        }
    }
    states
}

fn window_entry(window: &Value) -> Option<(u64, (String, bool))> {
    let id = window.get("id")?.as_u64()?;
    let app = window
        .get("app_id")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let focused = window
        .get("is_focused")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    Some((id, (app.to_owned(), focused)))
}

/// Applies one niri event to the window table.
fn apply_event(windows: &mut Windows, event: &Value) {
    if let Some(all) = event
        .pointer("/WindowsChanged/windows")
        .and_then(Value::as_array)
    {
        *windows = all.iter().filter_map(window_entry).collect();
    } else if let Some((id, entry)) = event
        .pointer("/WindowOpenedOrChanged/window")
        .and_then(window_entry)
    {
        if entry.1 {
            windows.values_mut().for_each(|w| w.1 = false);
        }
        windows.insert(id, entry);
    } else if let Some(id) = event.pointer("/WindowClosed/id").and_then(Value::as_u64) {
        windows.remove(&id);
    } else if let Some(change) = event.get("WindowFocusChanged") {
        let focus = change.get("id").and_then(Value::as_u64);
        for (id, window) in windows.iter_mut() {
            window.1 = Some(*id) == focus;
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
        apply_event(&mut windows, &event);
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

    #[test]
    fn focused_window_makes_its_app_active() {
        let mut windows = Windows::new();
        let ev = |s: &str| serde_json::from_str::<Value>(s).expect("json");
        apply_event(
            &mut windows,
            &ev(r#"{"WindowsChanged":{"windows":[
                {"id":1,"app_id":"a","is_focused":false},
                {"id":2,"app_id":"a","is_focused":false},
                {"id":3,"app_id":"b","is_focused":true},
                {"id":4,"app_id":null,"is_focused":false}]}}"#),
        );
        let states = app_states(&windows);
        assert_eq!(
            (states["a"], states["b"], states.len()),
            (RUNNING, ACTIVE, 2)
        );
        apply_event(&mut windows, &ev(r#"{"WindowFocusChanged":{"id":2}}"#));
        let states = app_states(&windows);
        assert_eq!((states["a"], states["b"]), (ACTIVE, RUNNING));
        apply_event(&mut windows, &ev(r#"{"WindowClosed":{"id":3}}"#));
        apply_event(&mut windows, &ev(r#"{"WindowFocusChanged":{"id":null}}"#));
        assert_eq!(app_states(&windows).get("b"), None);
        assert_eq!(app_states(&windows)["a"], RUNNING);
    }
}
