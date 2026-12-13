//! The GNOME screen cast API that niri (and GNOME itself) serves on the session bus.
//!
//! The user picks sources in a dialog, a `org.gnome.Mutter.ScreenCast` session records them
//! (`RecordMonitor`, `RecordWindow`, `RecordVirtual`), `Start` makes the compositor publish
//! PipeWire nodes, and the node ids come back through `PipeWireStreamAdded`. Monitors are
//! listed by `org.gnome.Mutter.DisplayConfig`, windows by `org.gnome.Shell.Introspect`, and
//! the PipeWire serial of a node is read from `pw-dump`.

use std::{collections::HashMap, pin::pin, sync::OnceLock, time::Duration};

use futures::{
    StreamExt,
    channel::oneshot,
    executor::block_on,
    future::{Either, join, select},
};
use zbus::{Connection, OwnedObjectPath, Structure, Variant, fdo, names::BusName, proxy};

use super::{
    Dict, MONITOR, Monitor, Properties, Source, Stream, Toplevel, VIRTUAL, WINDOW, WindowId,
    boolean, pair,
    session::{Cast as Running, Sessions, closed_by_compositor, lock},
    string, variant,
};
use crate::{APP_ID, bridge::unblock, portals::screenshot::sleep};

/// How long the compositor gets to publish the PipeWire nodes after `Start`.
const STREAM_TIMEOUT: Duration = Duration::from_secs(10);

/// The bus name that tells the compositor serves this API.
const SERVICE: &str = "org.gnome.Mutter.ScreenCast";

/// Whether something serves the GNOME screen cast API.
pub(super) async fn present() -> bool {
    async fn owned() -> zbus::Result<bool> {
        let connection = Connection::session().await?;
        let name = BusName::try_from(SERVICE)?;
        Ok(fdo::DBusProxy::new(&connection)
            .await?
            .name_has_owner(name)
            .await?)
    }
    owned().await.unwrap_or_else(|e| {
        log::warn!("cannot ask the bus who serves {SERVICE}: {e}");
        false
    })
}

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
pub(super) fn clean_title(title: &str) -> String {
    title
        .chars()
        .filter(|c| !('\u{2066}'..='\u{2069}').contains(c))
        .collect()
}

/// The windows that can be shared, oldest first, without this backend's own dialogs.
fn windows(list: HashMap<u64, Dict>) -> Vec<Toplevel> {
    let mut found: Vec<(u64, Toplevel)> = list
        .into_iter()
        .filter_map(|(id, props)| {
            let app_id = string(&props, "app-id").unwrap_or_default();
            let app_id = app_id
                .strip_suffix(".desktop")
                .unwrap_or(&app_id)
                .to_string();
            (app_id != APP_ID).then(|| {
                let window = Toplevel {
                    id: WindowId::Mutter(id),
                    app_id,
                    title: clean_title(&string(&props, "title").unwrap_or_default()),
                };
                (id, window)
            })
        })
        .collect();
    found.sort_by_key(|(id, _)| *id);
    found.into_iter().map(|(_, window)| window).collect()
}

/// Current monitors and windows; a service that does not answer counts as having none.
pub(super) async fn inventory(connection: &Connection) -> (Vec<Monitor>, Vec<Toplevel>) {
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

/// A running compositor session.
pub(crate) struct Cast {
    session: MutterSessionProxy<'static>,
    /// Dropping it tells the watcher thread to stop listening.
    _watch: oneshot::Sender<()>,
}

/// Stops the compositor session of a closed portal session.
pub(super) async fn stop(cast: Cast) {
    let Cast { session, _watch } = cast;
    drop(_watch);
    if let Err(e) = session.stop().await {
        log::debug!(
            "compositor session {} already stopped: {e}",
            session.inner().path()
        );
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
            Source::Window(Toplevel {
                id: WindowId::Mutter(id),
                ..
            }) => {
                props.insert("window-id", Variant::U64(*id));
                session.record_window(props).await?
            }
            Source::Window(_) => {
                return Err(zbus::Error::Failure(
                    "the window belongs to another screen cast backend".into(),
                ));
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
pub(super) async fn start(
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
        if state.cast.is_some() {
            // The guard stops the compositor session this Start made.
            log::warn!("session {session_handle} is already started");
            return None;
        }
        state.cast = Some(Running::Mutter(Cast {
            session: guard.disarm(),
            _watch: watch_tx,
        }));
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

/// Source types the compositor supports: monitors and windows always, virtual monitors
/// when its session object has `RecordVirtual`. Asked once, over a connection of its own
/// so the answer cannot wait on this service's own executor.
pub(super) async fn available_source_types() -> u32 {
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
        let xml = fdo::IntrospectableProxy::builder(&connection)
            .destination(SERVICE)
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

#[cfg(test)]
mod tests {
    use super::*;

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
