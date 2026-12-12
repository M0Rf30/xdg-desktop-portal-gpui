//! Which window has focus, for the "active window" screenshot on compositors other than niri.
//!
//! `ext-foreign-toplevel-list-v1` lists the windows we can capture but says nothing about
//! focus, so the focused window is found some other way and matched to the list by its
//! `app_id` and title:
//!
//! * sway: the focused node of `GET_TREE`;
//! * Hyprland: `j/activewindow`;
//! * any compositor with `zwlr_foreign_toplevel_manager_v1`: the window whose state has
//!   `activated`.
//!
//! The compositor's own IPC wins where there is one, since it answers without a window being
//! mapped by a taskbar protocol; the wlr protocol covers the rest (river, labwc, wayfire…).
//! Where none of them is there, the target is not offered at all.

use std::io;

use serde_json::Value;
use wayland_client::{
    Connection, Dispatch, Proxy, QueueHandle, event_created_child,
    globals::{GlobalListContents, registry_queue_init},
    protocol::wl_registry::WlRegistry,
};
use wayland_protocols_wlr::foreign_toplevel::v1::client::{
    zwlr_foreign_toplevel_handle_v1::{self, ZwlrForeignToplevelHandleV1},
    zwlr_foreign_toplevel_manager_v1::{self, ZwlrForeignToplevelManagerV1},
};

use crate::{
    capture::Toplevel,
    compositor::{hyprland, sway},
};

/// How the focused window is found.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Source {
    Sway,
    Hyprland,
    WlrForeignToplevel,
}

/// The way to find the focused window, given which IPCs exist and which globals the
/// compositor advertises.
pub fn source_of(sway: bool, hyprland: bool, interfaces: &[String]) -> Option<Source> {
    if sway {
        Some(Source::Sway)
    } else if hyprland {
        Some(Source::Hyprland)
    } else if interfaces
        .iter()
        .any(|i| i == ZwlrForeignToplevelManagerV1::interface().name)
    {
        Some(Source::WlrForeignToplevel)
    } else {
        None
    }
}

/// The window among `toplevels` that has focus; `None` when no window does or the focused
/// one is not in the list. Blocking.
pub fn focused(source: Source, toplevels: &[Toplevel]) -> io::Result<Option<Toplevel>> {
    let (app_id, title) = match source {
        Source::Sway => {
            let tree = sway::Ipc::connect()?.request(sway::GET_TREE, "")?;
            sway_focused(&tree)
        }
        Source::Hyprland => hyprland_active(&hyprland::request_json("j/activewindow")?),
        Source::WlrForeignToplevel => activated_window()?,
    }
    .unzip();
    let (Some(app_id), Some(title)) = (app_id, title) else {
        return Ok(None);
    };
    Ok(matching(toplevels, &app_id, &title).cloned())
}

/// The window of `toplevels` with this `app_id` and title; failing an exact match, the only
/// window of that application, since a title can change between two lookups.
fn matching<'a>(toplevels: &'a [Toplevel], app_id: &str, title: &str) -> Option<&'a Toplevel> {
    let same_app = |t: &&Toplevel| t.app_id.eq_ignore_ascii_case(app_id);
    let mut of_app = toplevels.iter().filter(same_app);
    toplevels
        .iter()
        .filter(same_app)
        .find(|t| t.title == title)
        .or_else(|| {
            let first = of_app.next()?;
            of_app.next().is_none().then_some(first)
        })
}

/// `(app_id, title)` of the focused window in sway's tree. Xwayland windows have no
/// `app_id`; their class stands in.
fn sway_focused(node: &Value) -> Option<(String, String)> {
    if node.get("focused").and_then(Value::as_bool) == Some(true) {
        let app_id = node
            .get("app_id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .or_else(|| node.get("window_properties")?.get("class")?.as_str());
        // A focused empty workspace or output has neither.
        if let Some(app_id) = app_id {
            let title = node.get("name").and_then(Value::as_str).unwrap_or_default();
            return Some((app_id.to_string(), title.to_string()));
        }
    }
    ["nodes", "floating_nodes"]
        .into_iter()
        .filter_map(|key| node.get(key)?.as_array())
        .flatten()
        .find_map(sway_focused)
}

/// `(class, title)` of Hyprland's active window; the reply is an empty object without one.
fn hyprland_active(reply: &Value) -> Option<(String, String)> {
    let class = reply.get("class")?.as_str().filter(|s| !s.is_empty())?;
    let title = reply
        .get("title")
        .and_then(Value::as_str)
        .unwrap_or_default();
    Some((class.to_string(), title.to_string()))
}

// zwlr_foreign_toplevel_management

/// `zwlr_foreign_toplevel_handle_v1.state` value of an activated window.
const ACTIVATED: u32 = zwlr_foreign_toplevel_handle_v1::State::Activated as u32;

/// Whether the `state` array (native-endian `u32`s) has `activated`.
fn has_activated(state: &[u8]) -> bool {
    state
        .as_chunks::<4>()
        .0
        .iter()
        .any(|c| u32::from_ne_bytes(*c) == ACTIVATED)
}

struct Window {
    proxy: ZwlrForeignToplevelHandleV1,
    app_id: String,
    title: String,
    activated: bool,
}

#[derive(Default)]
struct State {
    windows: Vec<Window>,
}

/// `(app_id, title)` of the window the compositor says is activated.
fn activated_window() -> io::Result<Option<(String, String)>> {
    let connection = Connection::connect_to_env().map_err(io::Error::other)?;
    let (globals, mut queue) =
        registry_queue_init::<State>(&connection).map_err(io::Error::other)?;
    let mut state = State::default();
    let manager: ZwlrForeignToplevelManagerV1 = globals
        .bind(&queue.handle(), 1..=3, ())
        .map_err(io::Error::other)?;
    // The windows, then their properties.
    queue.roundtrip(&mut state).map_err(io::Error::other)?;
    queue.roundtrip(&mut state).map_err(io::Error::other)?;
    let found = state
        .windows
        .iter()
        .find(|w| w.activated)
        .map(|w| (w.app_id.clone(), w.title.clone()));
    manager.stop();
    Ok(found)
}

impl Dispatch<WlRegistry, GlobalListContents> for State {
    fn event(
        _: &mut Self,
        _: &WlRegistry,
        _: <WlRegistry as Proxy>::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<ZwlrForeignToplevelManagerV1, ()> for State {
    fn event(
        state: &mut Self,
        _: &ZwlrForeignToplevelManagerV1,
        event: zwlr_foreign_toplevel_manager_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let zwlr_foreign_toplevel_manager_v1::Event::Toplevel { toplevel } = event {
            state.windows.push(Window {
                proxy: toplevel,
                app_id: String::new(),
                title: String::new(),
                activated: false,
            });
        }
    }

    event_created_child!(State, ZwlrForeignToplevelManagerV1, [
        zwlr_foreign_toplevel_manager_v1::EVT_TOPLEVEL_OPCODE => (ZwlrForeignToplevelHandleV1, ())
    ]);
}

impl Dispatch<ZwlrForeignToplevelHandleV1, ()> for State {
    fn event(
        state: &mut Self,
        proxy: &ZwlrForeignToplevelHandleV1,
        event: zwlr_foreign_toplevel_handle_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let Some(window) = state
            .windows
            .iter_mut()
            .find(|w| w.proxy.id() == proxy.id())
        else {
            return;
        };
        match event {
            zwlr_foreign_toplevel_handle_v1::Event::Title { title } => window.title = title,
            zwlr_foreign_toplevel_handle_v1::Event::AppId { app_id } => window.app_id = app_id,
            zwlr_foreign_toplevel_handle_v1::Event::State { state } => {
                window.activated = has_activated(&state);
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn toplevel(id: &str, app_id: &str, title: &str) -> Toplevel {
        Toplevel {
            identifier: id.into(),
            app_id: app_id.into(),
            title: title.into(),
        }
    }

    #[test]
    fn the_source_prefers_the_compositors_own_ipc() {
        let wlr = vec!["zwlr_foreign_toplevel_manager_v1".to_string()];
        assert_eq!(source_of(true, false, &wlr), Some(Source::Sway));
        assert_eq!(source_of(false, true, &wlr), Some(Source::Hyprland));
        assert_eq!(
            source_of(false, false, &wlr),
            Some(Source::WlrForeignToplevel)
        );
        assert_eq!(source_of(false, false, &[]), None);
    }

    #[test]
    fn sway_tree_gives_the_focused_leaf() {
        // A trimmed `swaymsg -t get_tree`: the output and workspace are "focused" in the
        // chain too, but only the leaf has an application.
        let tree = json!({
            "type": "root", "focused": false, "nodes": [{
                "type": "output", "name": "DP-1", "focused": false, "nodes": [{
                    "type": "workspace", "name": "1", "focused": false,
                    "nodes": [
                        {"type": "con", "app_id": "foot", "name": "~", "focused": false,
                         "nodes": [], "floating_nodes": []},
                        {"type": "con", "app_id": "org.mozilla.firefox",
                         "name": "Mozilla Firefox", "focused": true,
                         "nodes": [], "floating_nodes": []}
                    ],
                    "floating_nodes": []
                }],
                "floating_nodes": []
            }]
        });
        assert_eq!(
            sway_focused(&tree),
            Some(("org.mozilla.firefox".into(), "Mozilla Firefox".into()))
        );
    }

    #[test]
    fn sway_floating_and_xwayland_windows_are_found() {
        let tree = json!({
            "focused": false, "nodes": [{
                "focused": false, "nodes": [],
                "floating_nodes": [{
                    "focused": true, "app_id": null, "name": "Steam",
                    "window_properties": {"class": "steam"},
                    "nodes": [], "floating_nodes": []
                }]
            }],
            "floating_nodes": []
        });
        assert_eq!(sway_focused(&tree), Some(("steam".into(), "Steam".into())));
    }

    #[test]
    fn sway_with_an_empty_workspace_focused_has_no_window() {
        let tree = json!({
            "focused": false, "nodes": [{
                "type": "workspace", "focused": true, "name": "2",
                "nodes": [], "floating_nodes": []
            }],
            "floating_nodes": []
        });
        assert_eq!(sway_focused(&tree), None);
    }

    #[test]
    fn hyprland_reply_is_the_class_and_title() {
        assert_eq!(
            hyprland_active(&json!({
                "address": "0x55", "class": "kitty", "title": "nvim", "initialClass": "kitty"
            })),
            Some(("kitty".into(), "nvim".into()))
        );
        // No window: an empty object, or an empty class.
        assert_eq!(hyprland_active(&json!({})), None);
        assert_eq!(hyprland_active(&json!({"class": "", "title": ""})), None);
    }

    #[test]
    fn activated_is_one_of_the_state_values() {
        let state =
            |values: &[u32]| -> Vec<u8> { values.iter().flat_map(|v| v.to_ne_bytes()).collect() };
        assert!(has_activated(&state(&[0, 2])));
        assert!(!has_activated(&state(&[0, 1, 3])));
        assert!(!has_activated(&[]));
    }

    #[test]
    fn matching_prefers_the_title_then_the_only_window_of_the_app() {
        let list = [
            toplevel("1", "foot", "~"),
            toplevel("2", "foot", "htop"),
            toplevel("3", "Firefox", "Mozilla Firefox"),
        ];
        assert_eq!(
            matching(&list, "foot", "htop").map(|t| &*t.identifier),
            Some("2")
        );
        // The title moved on since the compositor was asked: two foot windows are ambiguous…
        assert_eq!(matching(&list, "foot", "vim"), None);
        // …but one Firefox is not, and the class case differs between protocols.
        assert_eq!(
            matching(&list, "firefox", "New Tab").map(|t| &*t.identifier),
            Some("3")
        );
        assert_eq!(matching(&list, "mpv", "x"), None);
    }
}
