//! Screen casts on compositors without the GNOME screen cast API (sway, Hyprland, and
//! anything that implements the standard capture protocols).
//!
//! Monitors come from `wl_output` and `xdg-output` ([`crate::outputs`]), windows from
//! `ext-foreign-toplevel-list-v1` ([`crate::capture::toplevels`]); both are the same
//! inventory the dialog shows on every compositor. Starting a source opens a
//! [`capture::Session`] on it and publishes it as a PipeWire node of its own through a
//! [`Producer`], so the stream results are known without asking the compositor or `pw-dump`:
//! the node id and serial are the producer's. A source that ends by itself (the window
//! closes, the output is unplugged) closes the whole session, the way the compositor
//! closing a GNOME session does.

use std::{collections::HashMap, io};

use futures::{executor::block_on, future::join};
use zbus::{Connection, OwnedObjectPath, Structure};

use super::{
    CURSOR_EMBEDDED, MONITOR, Monitor, Source, Stream, Toplevel, WINDOW, WindowId,
    session::{Cast, Sessions, closed_by_compositor, lock},
    variant,
};
use crate::{
    APP_ID,
    bridge::unblock,
    capture, outputs,
    pipewire_stream::{Producer, Spec},
};

/// The name of the PipeWire nodes.
const NODE_NAME: &str = "xdg-desktop-portal-gpui";

/// The most frames per second a node delivers; a consumer may ask for fewer.
const MAX_FPS: u32 = 60;

/// Source types this backend records: monitors always, windows when the compositor lists and
/// captures them. No virtual monitors: there is no protocol to make one.
pub(super) fn source_types(toplevels: bool) -> u32 {
    MONITOR | if toplevels { WINDOW } else { 0 }
}

/// The monitor as the dialog and `restore_data` know it. Its identity is its connector: the
/// protocols say nothing more stable about a display.
pub(super) fn monitors(outputs: &[outputs::Output]) -> Vec<Monitor> {
    outputs
        .iter()
        .map(|output| {
            // Compositors describe an output as "<make> <model> (<connector>)".
            let name = output
                .description
                .strip_suffix(&format!(" ({})", output.name))
                .unwrap_or(&output.description);
            let detail = if output.physical_width > 0 && output.physical_height > 0 {
                format!(
                    "{} · {}×{}",
                    output.name, output.physical_width, output.physical_height
                )
            } else {
                output.name.clone()
            };
            Monitor {
                connector: output.name.clone(),
                key: output.name.clone(),
                name: if name.is_empty() {
                    output.name.clone()
                } else {
                    name.to_string()
                },
                detail,
            }
        })
        .collect()
}

/// The windows that can be shared, in the compositor's order, without this backend's own
/// dialogs.
pub(super) fn windows(list: Vec<capture::Toplevel>) -> Vec<Toplevel> {
    list.into_iter()
        .filter_map(|window| {
            let app_id = window
                .app_id
                .strip_suffix(".desktop")
                .unwrap_or(&window.app_id)
                .to_string();
            (app_id != APP_ID).then_some(Toplevel {
                id: WindowId::Foreign(window.identifier),
                app_id,
                title: window.title,
            })
        })
        .collect()
}

/// Current monitors and windows; a compositor that does not answer counts as having none.
pub(super) async fn inventory(toplevels: bool) -> (Vec<Monitor>, Vec<Toplevel>) {
    let displays = async {
        unblock(outputs::list)
            .await
            .map(|list| monitors(&list))
            .unwrap_or_else(|e| {
                log::warn!("cannot list monitors: {e}");
                Vec::new()
            })
    };
    let windows = async {
        if !toplevels {
            return Vec::new();
        }
        unblock(capture::toplevels)
            .await
            .map(windows)
            .unwrap_or_else(|e| {
                log::warn!("cannot list windows: {e}");
                Vec::new()
            })
    };
    join(displays, windows).await
}

/// What a source is, as far as its stream's results go.
enum Captured<'a> {
    /// A monitor, with where the compositor has it now.
    Monitor(&'a outputs::Output),
    Window,
}

/// What to capture for `source`; an error saying why not.
fn plan<'a>(
    source: &Source,
    layout: &'a [outputs::Output],
) -> Result<(capture::Source, Captured<'a>), String> {
    match source {
        Source::Monitor(monitor) => {
            let output = layout
                .iter()
                .find(|o| o.name == monitor.connector)
                .ok_or_else(|| format!("the monitor {} is gone", monitor.connector))?;
            Ok((
                capture::Source::Output(monitor.connector.clone()),
                Captured::Monitor(output),
            ))
        }
        Source::Window(Toplevel {
            id: WindowId::Foreign(identifier),
            ..
        }) => Ok((
            capture::Source::Toplevel(identifier.clone()),
            Captured::Window,
        )),
        Source::Window(_) => Err("the window belongs to another screen cast backend".into()),
        Source::Virtual => Err("there are no virtual monitors without the GNOME API".into()),
    }
}

/// What the frontend reads about stream `id`: its source type, the node's `pipewire-serial`
/// when there is one, and where a monitor is in the compositor's space (`position`, `size`,
/// logical; the layout a remote-desktop client's coordinates are in, and what its `mapping_id`
/// refers to) or how large a window's frames are (`size`).
fn stream(
    id: usize,
    node: u32,
    source: &Source,
    captured: &Captured<'_>,
    frame: (u32, u32),
    serial: Option<u64>,
) -> Stream {
    let mut props = HashMap::new();
    props.insert("id".to_string(), variant(id.to_string()));
    props.insert("source_type".to_string(), variant(source.kind()));
    if let Some(serial) = serial {
        props.insert("pipewire-serial".to_string(), variant(serial));
    }
    let size = match captured {
        Captured::Monitor(output) => {
            let size = (output.width, output.height);
            props.insert(
                "position".to_string(),
                variant(Structure::from((output.x, output.y))),
            );
            props.insert("size".to_string(), variant(Structure::from(size)));
            props.insert("mapping_id".to_string(), variant(output.name.clone()));
            Some(size)
        }
        Captured::Window => {
            let size = (
                i32::try_from(frame.0).unwrap_or(i32::MAX),
                i32::try_from(frame.1).unwrap_or(i32::MAX),
            );
            props.insert("size".to_string(), variant(Structure::from(size)));
            None
        }
    };
    Stream {
        node,
        source: source.clone(),
        size,
        props,
    }
}

/// Opens the capture of `source` and publishes it as a PipeWire node. Blocking.
fn launch(
    source: capture::Source,
    cursor: bool,
    on_end: Box<dyn FnOnce(String) + Send>,
) -> io::Result<Producer> {
    let session = capture::Session::open(&source, cursor)?;
    Producer::start(
        Spec {
            name: NODE_NAME.into(),
            max_fps: MAX_FPS,
        },
        Box::new(session),
        on_end,
    )
}

/// What runs when a source ends by itself: the session is closed from a thread of its own,
/// as the producer that reports it cannot wait for itself.
fn ended(
    connection: &Connection,
    sessions: &Sessions,
    handle: &OwnedObjectPath,
) -> Box<dyn FnOnce(String) + Send> {
    let (connection, sessions, handle) = (connection.clone(), sessions.clone(), handle.clone());
    Box::new(move |reason| {
        log::info!("a source of {handle} is gone ({reason}): closing the session");
        std::thread::spawn(move || block_on(closed_by_compositor(&connection, &sessions, &handle)));
    })
}

/// Destroys the nodes of `producers`, which waits for their threads.
async fn release(producers: Vec<Producer>) {
    unblock(move || drop(producers)).await;
}

/// Captures `sources` for the session `handle` and keeps the nodes with the session, so
/// closing either ends both. `None` (logged) when a source cannot be captured or the session
/// went away meanwhile; nothing is left running then.
pub(super) async fn start(
    connection: &Connection,
    sessions: &Sessions,
    handle: &OwnedObjectPath,
    sources: &[Source],
    cursor_mode: u32,
) -> Option<Vec<Stream>> {
    let layout = if sources.iter().any(|s| matches!(s, Source::Monitor(_))) {
        match unblock(outputs::list).await {
            Ok(layout) => layout,
            Err(e) => {
                log::warn!("cannot list the monitors: {e}");
                return None;
            }
        }
    } else {
        Vec::new()
    };
    let cursor = cursor_mode == CURSOR_EMBEDDED;

    let mut producers = Vec::new();
    let mut streams = Vec::new();
    for (id, source) in sources.iter().enumerate() {
        let (what, captured) = match plan(source, &layout) {
            Ok(plan) => plan,
            Err(e) => {
                log::warn!("cannot capture a source: {e}");
                release(producers).await;
                return None;
            }
        };
        let on_end = ended(connection, sessions, handle);
        match unblock(move || launch(what, cursor, on_end)).await {
            Ok(producer) => {
                streams.push(stream(
                    id,
                    producer.node_id(),
                    source,
                    &captured,
                    producer.size(),
                    producer.serial(),
                ));
                producers.push(producer);
            }
            Err(e) => {
                log::warn!("cannot capture a source: {e}");
                release(producers).await;
                return None;
            }
        }
    }

    let attached = match lock(sessions).get_mut(handle) {
        // A overlapping Start must not replace the running cast.
        Some(state) if state.cast.is_none() => {
            state.cast = Some(Cast::Wayland(producers));
            None
        }
        Some(_) => Some((producers, "already started")),
        None => Some((producers, "closed while starting")),
    };
    if let Some((producers, why)) = attached {
        log::warn!("session {handle} {why}");
        release(producers).await;
        return None;
    }
    Some(streams)
}

#[cfg(test)]
mod tests {
    use super::*;
    use wayland_client::protocol::wl_output::Transform;
    use zbus::Variant;

    fn output(
        name: &str,
        description: &str,
        (x, y): (i32, i32),
        (width, height): (i32, i32),
    ) -> outputs::Output {
        outputs::Output {
            name: name.into(),
            description: description.into(),
            x,
            y,
            width,
            height,
            physical_width: width * 2,
            physical_height: height * 2,
            integer_scale: 2,
            transform: Transform::Normal,
        }
    }

    fn toplevel(identifier: &str, app_id: &str, title: &str) -> capture::Toplevel {
        capture::Toplevel {
            identifier: identifier.into(),
            app_id: app_id.into(),
            title: title.into(),
        }
    }

    fn pair_of(stream: &Stream, key: &str) -> Option<(i32, i32)> {
        super::super::pair(&stream.props, key)
    }

    #[test]
    fn monitors_are_named_by_their_description_and_identified_by_their_connector() {
        let found = monitors(&[
            output("DP-1", "Dell Inc. DELL U2720Q (DP-1)", (0, 0), (1920, 1080)),
            output("HEADLESS-1", "", (1920, 0), (800, 600)),
        ]);
        assert_eq!(found[0].connector, "DP-1");
        assert_eq!(found[0].key, "DP-1");
        assert_eq!(found[0].name, "Dell Inc. DELL U2720Q");
        assert_eq!(found[0].detail, "DP-1 · 3840×2160");
        assert_eq!(
            found[1].name, "HEADLESS-1",
            "no description falls back to the connector"
        );
    }

    #[test]
    fn windows_drop_this_backends_own_dialogs_and_desktop_suffixes() {
        let found = windows(vec![
            toplevel("a", "org.mozilla.firefox.desktop", "Inbox"),
            toplevel("b", APP_ID, "Screen Sharing"),
            toplevel("c", "foot", ""),
        ]);
        assert_eq!(
            found,
            [
                Toplevel {
                    id: WindowId::Foreign("a".into()),
                    app_id: "org.mozilla.firefox".into(),
                    title: "Inbox".into(),
                },
                Toplevel {
                    id: WindowId::Foreign("c".into()),
                    app_id: "foot".into(),
                    title: String::new(),
                },
            ]
        );
    }

    #[test]
    fn a_source_plans_the_capture_of_its_output_or_toplevel() {
        let layout = [output("DP-1", "", (0, 0), (1920, 1080))];
        let monitor = Source::Monitor(monitors(&layout)[0].clone());
        let (what, captured) = plan(&monitor, &layout).expect("planned");
        assert_eq!(what, capture::Source::Output("DP-1".into()));
        assert!(matches!(captured, Captured::Monitor(o) if o.name == "DP-1"));

        let window = Source::Window(windows(vec![toplevel("abc", "foot", "t")]).remove(0));
        let (what, captured) = plan(&window, &layout).expect("planned");
        assert_eq!(what, capture::Source::Toplevel("abc".into()));
        assert!(matches!(captured, Captured::Window));
    }

    #[test]
    fn a_source_that_cannot_be_captured_here_is_refused() {
        let layout = [output("DP-1", "", (0, 0), (1920, 1080))];
        let unplugged = Source::Monitor(monitors(&[output("DP-2", "", (0, 0), (1, 1))])[0].clone());
        assert!(plan(&unplugged, &layout).is_err());
        assert!(plan(&Source::Virtual, &layout).is_err());
        let gnome = Source::Window(Toplevel {
            id: WindowId::Mutter(5),
            app_id: "a".into(),
            title: "t".into(),
        });
        assert!(plan(&gnome, &layout).is_err());
    }

    #[test]
    fn a_monitor_stream_reports_its_logical_place_and_a_mapping_id() {
        let layout = [output("DP-1", "", (-1920, 120), (1920, 1080))];
        let source = Source::Monitor(monitors(&layout)[0].clone());
        let stream = stream(
            1,
            77,
            &source,
            &Captured::Monitor(&layout[0]),
            (3840, 2160),
            Some(4242),
        );
        assert_eq!(stream.node, 77);
        assert_eq!(stream.size, Some((1920, 1080)));
        assert_eq!(
            super::super::string(&stream.props, "id").as_deref(),
            Some("1")
        );
        assert_eq!(
            super::super::string(&stream.props, "mapping_id").as_deref(),
            Some("DP-1")
        );
        assert_eq!(pair_of(&stream, "position"), Some((-1920, 120)));
        assert_eq!(pair_of(&stream, "size"), Some((1920, 1080)));
        let kind = u32::try_from(stream.props["source_type"].try_clone().expect("clone"));
        assert_eq!(kind.ok(), Some(MONITOR));
        let serial = u64::try_from(stream.props["pipewire-serial"].try_clone().expect("clone"));
        assert_eq!(serial.ok(), Some(4242));
    }

    #[test]
    fn a_window_stream_has_a_size_but_no_position_and_no_serial_without_one() {
        let window = windows(vec![toplevel("abc", "foot", "t")]).remove(0);
        let stream = stream(
            0,
            9,
            &Source::Window(window),
            &Captured::Window,
            (640, 480),
            None,
        );
        assert_eq!(stream.size, None);
        assert_eq!(pair_of(&stream, "size"), Some((640, 480)));
        assert_eq!(pair_of(&stream, "position"), None);
        assert!(!stream.props.contains_key("pipewire-serial"));
        assert!(!stream.props.contains_key("mapping_id"));
        let kind = u32::try_from(stream.props["source_type"].try_clone().expect("clone"));
        assert_eq!(kind.ok(), Some(WINDOW));
    }

    #[test]
    fn streams_reach_the_frontend_as_node_and_properties() {
        let layout = [output("DP-1", "", (0, 0), (1920, 1080))];
        let source = Source::Monitor(monitors(&layout)[0].clone());
        let streams = [stream(
            0,
            5,
            &source,
            &Captured::Monitor(&layout[0]),
            (1, 1),
            Some(1),
        )];
        let value = super::super::streams_value(&streams).expect("encodes");
        let Variant::Array(array) = Variant::from(value) else {
            panic!("streams are an array");
        };
        let Some(Variant::Structure(entry)) = array.iter().next() else {
            panic!("a stream is a structure");
        };
        assert_eq!(array.iter().count(), 1);
        assert_eq!(entry.fields()[0].downcast_ref::<u32>().ok(), Some(5));
        let Variant::Dict(props) = &entry.fields()[1] else {
            panic!("the properties are a dictionary");
        };
        assert_eq!(props.iter().count(), 6);
    }
}

/// Runs the start path against the compositor of `WAYLAND_DISPLAY` and consumes what it
/// publishes from a PipeWire client of its own. Ignored by default: it needs a Wayland
/// compositor with the capture protocols (a headless sway will do) and a PipeWire daemon
/// (`PIPEWIRE_CONFIG_DIR` for the client library where its configuration is not installed).
#[cfg(test)]
mod live {
    use super::*;
    use pipewire as pw;
    use pw::{
        properties::properties,
        spa::{
            param::{
                ParamType,
                format::{FormatProperties, MediaSubtype, MediaType},
                video::VideoFormat,
            },
            pod::{ChoiceValue, Object, Pod, Property, Value, serialize::PodSerializer},
            utils::{Choice, ChoiceEnum, ChoiceFlags, Direction, Id, SpaTypes},
        },
        stream::{StreamFlags, StreamRc},
    };
    use std::{
        io::Cursor,
        sync::mpsc,
        time::{Duration, Instant},
    };

    /// What the consumer observed.
    enum Seen {
        /// The `object.serial` the registry reports for the node.
        Serial(u64),
        /// A frame with its size in rows and bytes.
        Frame { rows: u32, bytes: u32 },
    }

    /// Connects to `node` like a screen cast consumer would and reports what it sees until
    /// the returned sender is used.
    fn consume(
        node: u32,
        serial: Option<u64>,
    ) -> (
        mpsc::Receiver<Seen>,
        pw::channel::Sender<()>,
        std::thread::JoinHandle<()>,
    ) {
        let (seen_tx, seen_rx) = mpsc::channel();
        let (quit_tx, quit_rx) = pw::channel::channel::<()>();
        let thread = std::thread::spawn(move || {
            pw::init();
            let mainloop = pw::main_loop::MainLoopRc::new(None).expect("loop");
            let context = pw::context::ContextRc::new(&mainloop, None).expect("context");
            let core = context.connect_rc(None).expect("core");
            let registry = core.get_registry_rc().expect("registry");
            let _registry_listener = registry
                .add_listener_local()
                .global({
                    let seen = seen_tx.clone();
                    move |global| {
                        if global.id == node {
                            let serial = global
                                .props
                                .and_then(|props| props.get(*pw::keys::OBJECT_SERIAL))
                                .and_then(|s| s.parse().ok());
                            if let Some(serial) = serial {
                                let _ = seen.send(Seen::Serial(serial));
                            }
                        }
                    }
                })
                .register();

            let mut props = properties! {
                *pw::keys::MEDIA_TYPE => "Video",
                *pw::keys::MEDIA_CATEGORY => "Capture",
                *pw::keys::MEDIA_ROLE => "Screen",
            };
            if let Some(serial) = serial {
                props.insert("target.object", serial.to_string());
            }
            let stream =
                StreamRc::new(core.clone(), "screencast-live-test", props).expect("stream");
            let _listener = stream
                .add_local_listener_with_user_data(())
                .process({
                    let seen = seen_tx.clone();
                    move |stream, _| {
                        let Some(mut buffer) = stream.dequeue_buffer() else {
                            return;
                        };
                        let Some(data) = buffer.datas_mut().first_mut() else {
                            return;
                        };
                        let (size, stride) = (data.chunk().size(), data.chunk().stride());
                        if size > 0 && stride > 0 {
                            let _ = seen.send(Seen::Frame {
                                rows: size / stride as u32,
                                bytes: size,
                            });
                        }
                    }
                })
                .register()
                .expect("listener");

            let format = Object {
                type_: SpaTypes::ObjectParamFormat.as_raw(),
                id: ParamType::EnumFormat.as_raw(),
                properties: vec![
                    Property::new(
                        FormatProperties::MediaType.as_raw(),
                        Value::Id(Id(MediaType::Video.as_raw())),
                    ),
                    Property::new(
                        FormatProperties::MediaSubtype.as_raw(),
                        Value::Id(Id(MediaSubtype::Raw.as_raw())),
                    ),
                    Property::new(
                        FormatProperties::VideoFormat.as_raw(),
                        Value::Choice(ChoiceValue::Id(Choice(
                            ChoiceFlags::empty(),
                            ChoiceEnum::Enum {
                                default: Id(VideoFormat::BGRx.as_raw()),
                                alternatives: vec![
                                    Id(VideoFormat::BGRx.as_raw()),
                                    Id(VideoFormat::BGRA.as_raw()),
                                    Id(VideoFormat::RGBx.as_raw()),
                                    Id(VideoFormat::RGBA.as_raw()),
                                ],
                            },
                        ))),
                    ),
                ],
            };
            let bytes = PodSerializer::serialize(Cursor::new(Vec::new()), &Value::Object(format))
                .expect("format")
                .0
                .into_inner();
            let mut params = [Pod::from_bytes(&bytes).expect("pod")];
            let target = serial.is_none().then_some(node);
            stream
                .connect(
                    Direction::Input,
                    target,
                    StreamFlags::AUTOCONNECT | StreamFlags::MAP_BUFFERS,
                    &mut params,
                )
                .expect("connect");

            let _quit = quit_rx.attach(mainloop.loop_(), {
                let mainloop = mainloop.clone();
                move |()| mainloop.quit()
            });
            mainloop.run();
        });
        (seen_rx, quit_tx, thread)
    }

    /// Opens a session in a registry, as `CreateSession` does.
    fn open(sessions: &Sessions, name: &str) -> OwnedObjectPath {
        let handle = OwnedObjectPath::try_from(format!(
            "/org/freedesktop/portal/desktop/session/test/{name}"
        ))
        .expect("a path");
        lock(sessions).insert(handle.clone(), super::super::session::State::new(None));
        handle
    }

    fn connection() -> Connection {
        block_on(Connection::session()).expect("a session bus")
    }

    #[test]
    #[ignore = "needs a Wayland compositor with capture protocols and a PipeWire daemon"]
    fn an_output_is_published_as_a_node_that_delivers_frames() {
        let layout = outputs::list().expect("the outputs");
        let monitor = monitors(&layout)[0].clone();
        let output = layout[0].clone();
        let (connection, sessions) = (connection(), Sessions::default());
        let handle = open(&sessions, "live");
        let streams = block_on(start(
            &connection,
            &sessions,
            &handle,
            &[Source::Monitor(monitor)],
            CURSOR_EMBEDDED,
        ))
        .expect("started");
        let stream = &streams[0];
        let serial = u64::try_from(stream.props["pipewire-serial"].try_clone().expect("clone"))
            .expect("a serial");
        assert_eq!(
            super::super::string(&stream.props, "mapping_id").as_deref(),
            Some(output.name.as_str())
        );
        assert_eq!(stream.size, Some((output.width, output.height)));

        let (seen, quit, thread) = consume(stream.node, Some(serial));
        let deadline = Instant::now() + Duration::from_secs(20);
        let (mut registry_serial, mut frame) = (None, None);
        while frame.is_none() && Instant::now() < deadline {
            match seen.recv_timeout(Duration::from_millis(200)) {
                Ok(Seen::Serial(s)) => registry_serial = Some(s),
                Ok(Seen::Frame { rows, bytes }) => frame = Some((rows, bytes)),
                Err(_) => {}
            }
        }
        let _ = quit.send(());
        thread.join().expect("the consumer ends");
        let (rows, bytes) = frame.expect("a frame arrived");
        assert_eq!(
            registry_serial,
            Some(serial),
            "the registry reports the serial we returned"
        );
        assert_eq!(rows, output.physical_height as u32);
        assert!(bytes >= output.physical_width as u32 * rows * 4);
        println!(
            "node {} serial {serial}: a {rows}-row frame of {bytes} bytes",
            stream.node
        );

        lock(&sessions).remove(&handle);
    }

    /// Unplugs `output` from the sway this process talks to.
    fn unplug(output: &str) {
        let status = std::process::Command::new("swaymsg")
            .args(["output", output, "unplug"])
            .status()
            .expect("swaymsg runs");
        assert!(status.success(), "sway unplugs {output}");
    }

    #[test]
    #[ignore = "needs a headless sway with an output named by $LIVE_OUTPUT to unplug"]
    fn an_unplugged_output_closes_the_session() {
        let name = std::env::var("LIVE_OUTPUT").expect("LIVE_OUTPUT names the output to unplug");
        let layout = outputs::list().expect("the outputs");
        let monitor = monitors(&layout)
            .into_iter()
            .find(|m| m.connector == name)
            .expect("the output exists");
        let (connection, sessions) = (connection(), Sessions::default());
        let handle = open(&sessions, "unplug");
        let streams = block_on(start(
            &connection,
            &sessions,
            &handle,
            &[Source::Monitor(monitor)],
            CURSOR_EMBEDDED,
        ))
        .expect("started");
        assert!(lock(&sessions).contains_key(&handle));

        // A node captures only while somebody consumes it.
        let serial = u64::try_from(
            streams[0].props["pipewire-serial"]
                .try_clone()
                .expect("clone"),
        )
        .expect("a serial");
        let (seen, quit, thread) = consume(streams[0].node, Some(serial));
        let deadline = Instant::now() + Duration::from_secs(20);
        let mut framed = false;
        while !framed && Instant::now() < deadline {
            framed = matches!(
                seen.recv_timeout(Duration::from_millis(200)),
                Ok(Seen::Frame { .. })
            );
        }
        assert!(framed, "a frame arrived before the unplug");

        unplug(&name);
        let deadline = Instant::now() + Duration::from_secs(10);
        while lock(&sessions).contains_key(&handle) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(100));
        }
        let _ = quit.send(());
        thread.join().expect("the consumer ends");
        assert!(
            !lock(&sessions).contains_key(&handle),
            "the session was closed"
        );
    }

    #[test]
    #[ignore = "needs a compositor with a window: LIVE_APP and LIVE_TITLE name it"]
    fn a_window_is_published_as_a_node_that_delivers_frames() {
        let app = std::env::var("LIVE_APP").expect("LIVE_APP");
        let title = std::env::var("LIVE_TITLE").expect("LIVE_TITLE");
        let found = windows(capture::toplevels().expect("the toplevels"));
        let window = found
            .into_iter()
            .find(|w| w.app_id == app && w.title == title)
            .expect("the window is listed");
        let (connection, sessions) = (connection(), Sessions::default());
        let handle = open(&sessions, "window");
        let streams = block_on(start(
            &connection,
            &sessions,
            &handle,
            &[Source::Window(window)],
            CURSOR_EMBEDDED,
        ))
        .expect("started");
        let serial = u64::try_from(
            streams[0].props["pipewire-serial"]
                .try_clone()
                .expect("clone"),
        )
        .expect("a serial");
        let size = super::super::pair(&streams[0].props, "size").expect("a size");
        let (seen, quit, thread) = consume(streams[0].node, Some(serial));
        let deadline = Instant::now() + Duration::from_secs(20);
        let mut frame = None;
        while frame.is_none() && Instant::now() < deadline {
            if let Ok(Seen::Frame { rows, bytes }) = seen.recv_timeout(Duration::from_millis(200)) {
                frame = Some((rows, bytes));
            }
        }
        let _ = quit.send(());
        thread.join().expect("the consumer ends");
        let (rows, _) = frame.expect("a frame arrived");
        println!(
            "window node {} serial {serial}: size {size:?}, {rows} rows",
            streams[0].node
        );
        assert_eq!(i32::try_from(rows).ok(), Some(size.1));
    }
}
