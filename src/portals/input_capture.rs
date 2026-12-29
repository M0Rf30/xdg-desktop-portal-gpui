//! `org.freedesktop.impl.portal.InputCapture`: lets an app, typically one that shares a
//! keyboard and mouse between computers, take over this computer's input when the pointer
//! reaches an edge of the screen, and receive it over EIS.
//!
//! The app gets the layout of the monitors (`GetZones`), places pointer barriers on their
//! outer edges (`SetPointerBarriers`), asks for an EIS connection (`ConnectToEIS`) and
//! enables the session. When the pointer crosses a barrier, `Activated` is emitted, the
//! pointer and keyboard stop reaching this desktop and arrive over EIS as a receiver context
//! sees them, with the `activation_id` as the sequence of `start_emulating`. `Release` gives
//! the input back, with a hint for where the cursor reappears.
//!
//! Every Wayland compositor with `wlr-layer-shell`, `pointer-constraints` and `relative-pointer`
//! can do this (see [`crate::input_capture`] for how); on others session creation fails, which
//! an application treats as the portal being unavailable. Keyboard and pointer are offered,
//! touch is not.
//!
//! # Sessions
//!
//! The interface is at version 2. `CreateSession2` makes a session that has nothing yet, and
//! `Start` asks the user which of the capabilities the app asked for it may have, or, when the
//! app brings the `restore_data` of an earlier session that covers them, does not ask. With
//! `persist_mode` set, the answer comes back as `restore_data` for the frontend to keep.
//! Everything but `Start` and closing fails on a session that was not started. The version 1
//! `CreateSession` asks and starts in one call, for frontends that do not know version 2.
//!
//! # Signals
//!
//! `Activated` and `Deactivated` come with the activation id and cursor position. The portal
//! emits what the app did not cause itself: `Deactivated` when the compositor takes a capture
//! away, and `Disabled` (after a `Deactivated` for a capture under way) when the session cannot
//! go on, because the monitors changed or the compositor connection is gone. What the app asks
//! for is answered by the call: `Release`, `Disable` and closing the session announce nothing,
//! and a capture they end gets no `Deactivated`. `ZonesChanged` names the invalidated
//! `zone_set` and comes after the `Disabled` the change caused. A session whose zones changed
//! has no barriers and is disabled: the app sets them again and enables. `SetPointerBarriers`
//! likewise leaves the session disabled, without a `Disabled`, until it enables again.

mod consent;
#[cfg(test)]
mod live;

use std::{
    collections::HashMap,
    sync::{Arc, Mutex, OnceLock, Weak},
};

use futures::{
    StreamExt,
    channel::mpsc::{UnboundedReceiver, unbounded},
    executor::block_on,
};
use zbus::{
    Connection, ObjectPath, ObjectServer, OwnedObjectPath, OwnedVariant, Structure, Variant, fdo,
    message::Header, object_server::SignalEmitter,
};

use crate::{
    OBJECT_PATH,
    bridge::{Ui, unblock},
    desktop, dialog, frontend,
    input_capture::{
        self, Capturer, Event,
        eis::{self, Config},
        geometry::{self, Barrier, Zone, ZoneSet},
    },
    outputs::{self, Output},
    request::{self, Response, Results},
};
use consent::Ask;

/// `SupportedCapabilities` and `capabilities` bits.
const KEYBOARD: u32 = 1;
const POINTER: u32 = 2;

/// The most barriers one `SetPointerBarriers` call may place; the rest fail. Each barrier is
/// a surface on the compositor, and no layout needs more than a few per monitor edge.
const MAX_BARRIERS: usize = 64;

type Dict = HashMap<String, OwnedVariant>;

/// What this compositor supports, once it has said so. Only an answer that the compositor
/// does it is kept: a compositor that is not (yet) there may be later.
static SUPPORTED: OnceLock<u32> = OnceLock::new();

/// The capabilities this compositor can capture: keyboard and pointer, or nothing.
async fn supported_capabilities() -> Result<u32, String> {
    if let Some(supported) = SUPPORTED.get() {
        return Ok(*supported);
    }
    unblock(input_capture::supported)
        .await
        .map_err(|e| e.to_string())?;
    Ok(*SUPPORTED.get_or_init(|| KEYBOARD | POINTER))
}

/// The `vendor` that `restore_data` is written under, and the version of its layout.
const RESTORE_PROVIDER: &str = "GPUI";
const RESTORE_VERSION: u32 = 1;

/// What the session does with EIS.
enum Transport {
    Idle,
    Connecting,
    Serving(#[allow(dead_code)] eis::Server),
}

/// One session.
struct State {
    capturer: Capturer,
    zones: Mutex<ZoneSet>,
    /// The capabilities the user allowed. Unset until the session is started.
    granted: OnceLock<u32>,
    transport: Mutex<Transport>,
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

impl State {
    /// Follows a change of the monitors. `Some(old)` when the zones differ, `old` being the
    /// `zone_set` that is no longer valid; the session is then disabled and without barriers.
    fn refresh(&self, outputs: &[Output]) -> Option<u32> {
        let old = lock(&self.zones).update(Zone::all(outputs))?;
        self.capturer.invalidate();
        Some(old)
    }
}

type Sessions = Arc<Mutex<HashMap<OwnedObjectPath, Arc<State>>>>;

pub struct Portal {
    ui: Ui,
    sessions: Sessions,
}

impl Portal {
    pub fn new(ui: Ui) -> Self {
        Self {
            ui,
            sessions: Sessions::default(),
        }
    }

    fn session(&self, handle: &OwnedObjectPath) -> Option<Arc<State>> {
        let session = lock(&self.sessions).get(handle).cloned();
        if session.is_none() {
            log::warn!("unknown input capture session {handle}");
        }
        session
    }

    /// The session, if it has been started: what can be asked of it is not available before.
    fn started(&self, handle: &OwnedObjectPath) -> Option<Arc<State>> {
        let session = self.session(handle)?;
        if session.granted.get().is_none() {
            log::warn!("input capture session {handle} was not started");
            return None;
        }
        Some(session)
    }
}

/// Makes the session `handle`: its capture engine, its object on the bus and the thread
/// that turns what the engine reports into signals. `granted` is what it may capture
/// when it starts as it is made.
async fn make_session(
    sessions: &Sessions,
    connection: &Connection,
    handle: &OwnedObjectPath,
    granted: Option<u32>,
) -> Result<(), String> {
    let (events, receiver) = unbounded();
    let (capturer, zones) = unblock(move || {
        let capturer = Capturer::connect(events).map_err(|e| e.to_string())?;
        let outputs = outputs::list().map_err(|e| e.to_string())?;
        Ok::<_, String>((capturer, ZoneSet::new(Zone::all(&outputs))))
    })
    .await?;
    let state = Arc::new(State {
        capturer,
        zones: Mutex::new(zones),
        granted: OnceLock::new(),
        transport: Mutex::new(Transport::Idle),
    });
    if let Some(granted) = granted {
        let _ = state.granted.set(granted);
    }
    let object = Session {
        handle: handle.clone(),
        sessions: sessions.clone(),
    };
    connection
        .object_server()
        .at(handle, object)
        .await
        .map_err(|e| format!("cannot export session {handle}: {e}"))?;
    forward(
        connection.clone(),
        handle.clone(),
        Arc::downgrade(&state),
        sessions.clone(),
        receiver,
    );
    lock(sessions).insert(handle.clone(), state);
    Ok(())
}

/// What of the `requested` capabilities this compositor can capture; `None` when it cannot
/// capture any of them.
async fn offered(app_id: &str, requested: u32) -> Option<u32> {
    let supported = match supported_capabilities().await {
        Ok(supported) => supported,
        Err(e) => {
            log::warn!("cannot capture input on this compositor: {e}");
            return None;
        }
    };
    let offered = requested & supported;
    if offered == 0 {
        log::warn!(
            "{app_id} asked for capabilities {requested:#b}, of which only {supported:#b} can be had"
        );
        return None;
    }
    Some(offered)
}

/// What the user is asked, and what they allow: `Ok(capabilities)`, or the response to give
/// when they cancel or there is no dialog to show.
async fn consent(
    ui: &Ui,
    parent_window: &str,
    app_id: String,
    offered: u32,
) -> Result<u32, Response> {
    let app_name = if app_id.is_empty() {
        None
    } else {
        Some(unblock(move || desktop::app_info(&app_id).name).await)
    };
    let grant = dialog::answered(
        consent::ask(
            ui,
            parent_window,
            Ask {
                app_name,
                keyboard: offered & KEYBOARD != 0,
                pointer: offered & POINTER != 0,
            },
        )
        .await,
    )?;
    Ok(if grant.keyboard { KEYBOARD } else { 0 } | if grant.pointer { POINTER } else { 0 })
}

/// `restore_data` as `(suv)`: the vendor, the layout version, and the capabilities that were
/// allowed.
fn encode_restore(granted: u32) -> zbus::Result<OwnedVariant> {
    let data = Structure::builder()
        .add_field(RESTORE_PROVIDER.to_string())
        .add_field(RESTORE_VERSION)
        .append_field(Variant::Variant(Box::new(Variant::from(granted))))
        .build()?;
    Variant::Structure(data).try_into()
}

/// The capabilities [`encode_restore`] stored; `None` for other vendors, versions or shapes.
fn decode_restore(data: &OwnedVariant) -> Option<u32> {
    let Variant::Structure(data) = Variant::from(data.try_clone().ok()?) else {
        return None;
    };
    let [vendor, version, payload] = data.fields() else {
        return None;
    };
    if vendor.downcast_ref::<&str>().ok()? != RESTORE_PROVIDER
        || version.downcast_ref::<u32>().ok()? != RESTORE_VERSION
    {
        return None;
    }
    let Variant::Variant(payload) = payload else {
        return None;
    };
    payload.downcast_ref::<u32>().ok()
}

/// Whether `restore_data` lets a start for `offered` go ahead without asking: it does when
/// what was allowed before covers all of it.
fn restored(options: &Dict, offered: u32) -> bool {
    options
        .get("restore_data")
        .and_then(decode_restore)
        .is_some_and(|stored| stored & offered == offered)
}

fn u32_of(dict: &Dict, key: &str) -> Option<u32> {
    dict.get(key)
        .and_then(|v| u32::try_from(v.try_clone().ok()?).ok())
}

/// A `Barrier` from an entry of `SetPointerBarriers`' `barriers`: `barrier_id` (`u`) and
/// `position` (`(iiii)`, as x1, y1, x2, y2). The id is returned in the error when there is one.
fn barrier_of(entry: &Dict) -> Result<Barrier, u32> {
    let id = u32_of(entry, "barrier_id").ok_or(0u32)?;
    let (x1, y1, x2, y2) = entry
        .get("position")
        .and_then(|v| <(i32, i32, i32, i32)>::try_from(v.try_clone().ok()?).ok())
        .ok_or(id)?;
    Ok(Barrier { id, x1, y1, x2, y2 })
}

/// What `SetPointerBarriers` comes to.
#[derive(Debug, PartialEq)]
struct Plan {
    /// The strips to put on screen; `None` leaves the barriers as they are.
    strips: Option<Vec<geometry::Strip>>,
    /// The ids of the barriers that cannot be had.
    failed: Vec<u32>,
}

/// Works out what to do for `entries`, set against the zone set `zone_set`. A set that is not
/// the current one fails every barrier, since the app placed them against zones that are no
/// longer there, and changes nothing.
fn plan(entries: &[Dict], zone_set: u32, zones: &ZoneSet) -> Plan {
    let mut barriers = Vec::new();
    let mut failed = Vec::new();
    for (at, entry) in entries.iter().enumerate() {
        match barrier_of(entry) {
            Ok(barrier) if at < MAX_BARRIERS => barriers.push(barrier),
            Ok(barrier) => failed.push(barrier.id),
            Err(id) => failed.push(id),
        }
    }
    if zone_set != zones.serial() {
        log::debug!(
            "barriers set against zone set {zone_set}, the current one is {}",
            zones.serial()
        );
        failed.extend(barriers.iter().map(|b| b.id));
        return Plan {
            strips: None,
            failed,
        };
    }
    let (strips, refused) = geometry::place_all(&barriers, zones.zones());
    failed.extend(refused);
    Plan {
        strips: Some(strips),
        failed,
    }
}

/// `value` as a result entry.
fn wire<T>(value: T) -> OwnedVariant
where
    Variant<'static>: From<T>,
{
    Variant::from(value)
        .try_into()
        .expect("a value without file descriptors")
}

/// What the portal tells of a capture: `Activated` and `Deactivated` options.
fn activation_options(
    id: u32,
    position: (f64, f64),
    barrier_id: Option<u32>,
) -> HashMap<&'static str, Variant<'static>> {
    let mut options = HashMap::from([
        ("activation_id", Variant::from(id)),
        ("cursor_position", Variant::from(position)),
    ]);
    if let Some(barrier_id) = barrier_id {
        options.insert("barrier_id", Variant::from(barrier_id));
    }
    options
}

/// Emits the signals for `events` until the session is gone. A thread of its own, like the
/// other background listeners: nothing here waits on anything but the next event.
fn forward(
    connection: Connection,
    session: OwnedObjectPath,
    state: Weak<State>,
    sessions: Sessions,
    mut events: UnboundedReceiver<Event>,
) {
    let spawned = std::thread::Builder::new()
        .name("input-capture-signals".into())
        .spawn(move || {
            block_on(async move {
                let emitter = match SignalEmitter::new(&connection, OBJECT_PATH) {
                    Ok(emitter) => emitter,
                    Err(e) => {
                        log::warn!("cannot emit the input capture signals: {e}");
                        return;
                    }
                };
                // The zone sets that changed, until the session has been disabled for it.
                let mut invalidated = std::collections::VecDeque::new();
                while let Some(event) = events.next().await {
                    let sent = match event {
                        Event::Activated {
                            id,
                            barrier_id,
                            position,
                        } => {
                            let options = activation_options(id, position, Some(barrier_id));
                            Portal::activated(&emitter, session.as_ref(), options).await
                        }
                        Event::Deactivated { id, position } => {
                            let options = activation_options(id, position, None);
                            Portal::deactivated(&emitter, session.as_ref(), options).await
                        }
                        Event::Disabled => {
                            Portal::disabled(&emitter, session.as_ref(), HashMap::new()).await
                        }
                        Event::OutputsChanged => {
                            let Some(state) = state.upgrade() else {
                                break;
                            };
                            match outputs::list() {
                                Ok(list) => match state.refresh(&list) {
                                    Some(old) => invalidated.push_back(old),
                                    None => state.capturer.settled(),
                                },
                                Err(e) => {
                                    log::warn!("cannot read the monitor layout: {e}");
                                    state.capturer.settled();
                                }
                            }
                            continue;
                        }
                        Event::Invalidated => {
                            let Some(zone_set) = invalidated.pop_front() else {
                                continue;
                            };
                            let options = HashMap::from([("zone_set", Variant::from(zone_set))]);
                            Portal::zones_changed(&emitter, session.as_ref(), options).await
                        }
                        Event::Gone => {
                            log::warn!("the compositor connection of {session} is gone");
                            if let Err(e) =
                                Portal::disabled(&emitter, session.as_ref(), HashMap::new()).await
                            {
                                log::warn!("cannot tell {session} what happened to it: {e}");
                            }
                            // Nothing more can come of it: the session ends, for the app and
                            // the frontend alike.
                            end_session(&connection, &sessions, &session).await;
                            break;
                        }
                    };
                    if let Err(e) = sent {
                        log::warn!("cannot tell {session} what happened to it: {e}");
                    }
                }
            });
        });
    if let Err(e) = spawned {
        log::warn!("cannot start the input capture signal thread: {e}");
    }
}

/// Ends the session `handle` on the portal's own account: its capture engine is dropped, its
/// object leaves the bus, and the `Closed` signal tells the frontend, which closes the
/// session for the app.
async fn end_session(connection: &Connection, sessions: &Sessions, handle: &OwnedObjectPath) {
    let state = lock(sessions).remove(handle);
    match SignalEmitter::new(connection, handle.as_ref()) {
        Ok(emitter) => {
            if let Err(e) = Session::closed(&emitter).await {
                log::warn!("cannot tell that {handle} is closed: {e}");
            }
        }
        Err(e) => log::warn!("cannot tell that {handle} is closed: {e}"),
    }
    if let Err(e) = connection
        .object_server()
        .remove::<Session, _>(handle)
        .await
    {
        log::debug!("session {handle} already gone: {e}");
    }
    drop(state);
}

fn ok() -> Response {
    (request::SUCCESS, Results::new())
}

#[zbus::interface(name = "org.freedesktop.impl.portal.InputCapture")]
impl Portal {
    /// Version 1: asks the user and starts the session in one call.
    #[zbus(out_args("response", "results"))]
    #[allow(clippy::too_many_arguments)]
    async fn create_session(
        &self,
        #[zbus(connection)] connection: &Connection,
        #[zbus(header)] header: Header<'_>,
        handle: OwnedObjectPath,
        session_handle: OwnedObjectPath,
        app_id: String,
        parent_window: String,
        options: Dict,
    ) -> Response {
        let ui = self.ui.clone();
        let sessions = self.sessions.clone();
        let bus = connection.clone();
        let work = async move {
            let requested = u32_of(&options, "capabilities").unwrap_or(KEYBOARD | POINTER);
            let Some(offered) = offered(&app_id, requested).await else {
                return request::failed();
            };
            let granted = match consent(&ui, &parent_window, app_id, offered).await {
                Ok(granted) => granted,
                Err(response) => return response,
            };
            if let Err(e) = make_session(&sessions, &bus, &session_handle, Some(granted)).await {
                log::warn!("cannot start input capture: {e}");
                return request::failed();
            }
            frontend::owns(&bus, &header, &session_handle, frontend::Kind::Session).await;
            let mut results = Results::new();
            results.insert("capabilities".into(), wire(granted));
            (request::SUCCESS, results)
        };
        request::run(connection, handle, work).await
    }

    /// Version 2: makes the session, which `Start` then starts.
    async fn create_session2(
        &self,
        #[zbus(connection)] connection: &Connection,
        #[zbus(header)] header: Header<'_>,
        session_handle: OwnedObjectPath,
        _app_id: String,
        _options: Dict,
    ) -> fdo::Result<Results> {
        if let Err(e) = supported_capabilities().await {
            log::warn!("cannot capture input on this compositor: {e}");
            return Err(fdo::Error::Failed(
                "Input capture is not available on this compositor".into(),
            ));
        }
        make_session(&self.sessions, connection, &session_handle, None)
            .await
            .map_err(|e| {
                log::warn!("cannot create an input capture session: {e}");
                fdo::Error::Failed("Cannot create the session".into())
            })?;
        frontend::owns(
            connection,
            &header,
            &session_handle,
            frontend::Kind::Session,
        )
        .await;
        Ok(Results::new())
    }

    /// Version 2: asks the user (unless `restore_data` already covers the request) and
    /// starts the session.
    #[zbus(out_args("response", "results"))]
    async fn start(
        &self,
        #[zbus(connection)] connection: &Connection,
        handle: OwnedObjectPath,
        session_handle: OwnedObjectPath,
        app_id: String,
        parent_window: String,
        options: Dict,
    ) -> Response {
        let ui = self.ui.clone();
        let session = self.session(&session_handle);
        let work = async move {
            let Some(state) = session else {
                return request::failed();
            };
            if state.granted.get().is_some() {
                log::warn!("input capture session {session_handle} is already started");
                return request::failed();
            }
            let Some(requested) = u32_of(&options, "capabilities").filter(|c| *c != 0) else {
                log::warn!("{app_id} started a session without capabilities");
                return request::failed();
            };
            let Some(offered) = offered(&app_id, requested).await else {
                return request::failed();
            };
            let granted = if restored(&options, offered) {
                offered
            } else {
                match consent(&ui, &parent_window, app_id, offered).await {
                    Ok(granted) => granted,
                    Err(response) => return response,
                }
            };
            if state.granted.set(granted).is_err() {
                log::warn!("input capture session {session_handle} was started twice");
                return request::failed();
            }
            let mut results = Results::new();
            results.insert("capabilities".into(), wire(granted));
            results.insert("clipboard_enabled".into(), wire(false));
            if u32_of(&options, "persist_mode").is_some_and(|mode| mode != 0) {
                match encode_restore(granted) {
                    Ok(data) => {
                        results.insert("restore_data".into(), data);
                    }
                    Err(e) => log::warn!("cannot remember what was allowed: {e}"),
                }
            }
            (request::SUCCESS, results)
        };
        request::run(connection, handle, work).await
    }

    #[zbus(out_args("response", "results"))]
    async fn get_zones(
        &self,
        #[zbus(connection)] connection: &Connection,
        handle: OwnedObjectPath,
        session_handle: OwnedObjectPath,
        _app_id: String,
        _options: Dict,
    ) -> Response {
        let Some(state) = self.started(&session_handle) else {
            return request::failed();
        };
        let work = async move {
            let zones = lock(&state.zones);
            let mut results = Results::new();
            results.insert("zones".into(), wire(zones.wire()));
            results.insert("zone_set".into(), wire(zones.serial()));
            (request::SUCCESS, results)
        };
        request::run(connection, handle, work).await
    }

    #[allow(clippy::too_many_arguments)]
    #[zbus(out_args("response", "results"))]
    async fn set_pointer_barriers(
        &self,
        #[zbus(connection)] connection: &Connection,
        handle: OwnedObjectPath,
        session_handle: OwnedObjectPath,
        _app_id: String,
        _options: Dict,
        barriers: Vec<Dict>,
        zone_set: u32,
    ) -> Response {
        let Some(state) = self.started(&session_handle) else {
            return request::failed();
        };
        let work = async move {
            // Holding the lock until the strips are sent keeps a layout change from landing
            // between the check against the zones and the change of barriers.
            let zones = lock(&state.zones);
            let Plan { strips, failed } = plan(&barriers, zone_set, &zones);
            if let Some(strips) = strips {
                state.capturer.set_barriers(strips, zones.zones());
            }
            drop(zones);
            let mut results = Results::new();
            results.insert("failed_barriers".into(), wire(failed));
            (request::SUCCESS, results)
        };
        request::run(connection, handle, work).await
    }

    #[zbus(out_args("response", "results"))]
    async fn enable(
        &self,
        session_handle: OwnedObjectPath,
        _app_id: String,
        _options: Dict,
    ) -> Response {
        let Some(state) = self.started(&session_handle) else {
            return request::failed();
        };
        if !matches!(*lock(&state.transport), Transport::Serving(_)) {
            log::warn!("{session_handle} was enabled before it connected to EIS");
            return request::failed();
        }
        state.capturer.enable();
        ok()
    }

    #[zbus(out_args("response", "results"))]
    async fn disable(
        &self,
        session_handle: OwnedObjectPath,
        _app_id: String,
        _options: Dict,
    ) -> Response {
        let Some(state) = self.started(&session_handle) else {
            return request::failed();
        };
        state.capturer.disable();
        ok()
    }

    #[zbus(out_args("response", "results"))]
    async fn release(
        &self,
        session_handle: OwnedObjectPath,
        _app_id: String,
        options: Dict,
    ) -> Response {
        let Some(state) = self.started(&session_handle) else {
            return request::failed();
        };
        let Some(id) = u32_of(&options, "activation_id") else {
            log::warn!("{session_handle} released without an activation_id");
            return request::failed();
        };
        let position = options
            .get("cursor_position")
            .and_then(|v| <(f64, f64)>::try_from(v.try_clone().ok()?).ok());
        state.capturer.release(id, position);
        ok()
    }

    #[zbus(name = "ConnectToEIS", out_args("fd"))]
    async fn connect_to_eis(
        &self,
        session_handle: OwnedObjectPath,
        _app_id: String,
        _options: Dict,
    ) -> fdo::Result<zbus::OwnedFd> {
        let state = self
            .started(&session_handle)
            .ok_or_else(|| fdo::Error::Failed("Unknown or unstarted session".into()))?;
        {
            let mut transport = lock(&state.transport);
            // A server whose client has gone no longer counts as connected.
            let gone = matches!(&*transport, Transport::Serving(server) if !server.feed().alive());
            if !gone && !matches!(*transport, Transport::Idle) {
                return Err(fdo::Error::Failed("Session is already connected".into()));
            }
            *transport = Transport::Connecting;
        }
        let granted = state.granted.get().copied().unwrap_or(0);
        let config = Config {
            keyboard: granted & KEYBOARD != 0,
            pointer: granted & POINTER != 0,
        };
        let served = {
            let state = state.clone();
            unblock(move || state.capturer.serve_eis(config)).await
        };
        let mut transport = lock(&state.transport);
        match served {
            Ok((server, fd)) => {
                *transport = Transport::Serving(server);
                Ok(fd.into())
            }
            Err(e) => {
                *transport = Transport::Idle;
                Err(fdo::Error::Failed(format!("cannot serve EIS: {e}")))
            }
        }
    }

    #[zbus(signal)]
    async fn disabled(
        emitter: &SignalEmitter<'_>,
        session_handle: ObjectPath<'_>,
        options: HashMap<&str, Variant<'_>>,
    ) -> zbus::Result<()>;

    #[zbus(signal)]
    async fn activated(
        emitter: &SignalEmitter<'_>,
        session_handle: ObjectPath<'_>,
        options: HashMap<&str, Variant<'_>>,
    ) -> zbus::Result<()>;

    #[zbus(signal)]
    async fn deactivated(
        emitter: &SignalEmitter<'_>,
        session_handle: ObjectPath<'_>,
        options: HashMap<&str, Variant<'_>>,
    ) -> zbus::Result<()>;

    #[zbus(signal)]
    async fn zones_changed(
        emitter: &SignalEmitter<'_>,
        session_handle: ObjectPath<'_>,
        options: HashMap<&str, Variant<'_>>,
    ) -> zbus::Result<()>;

    #[zbus(property, name = "SupportedCapabilities")]
    async fn supported_capabilities(&self) -> u32 {
        supported_capabilities().await.unwrap_or_else(|e| {
            log::debug!("input capture is not available: {e}");
            0
        })
    }

    #[zbus(property, name = "version")]
    fn version(&self) -> u32 {
        2
    }
}

/// The `org.freedesktop.impl.portal.Session` object the frontend closes.
struct Session {
    handle: OwnedObjectPath,
    sessions: Sessions,
}

#[zbus::interface(name = "org.freedesktop.impl.portal.Session")]
impl Session {
    async fn close(&self, #[zbus(object_server)] server: &ObjectServer) {
        frontend::forget(&self.handle);
        let state = lock(&self.sessions).remove(&self.handle);
        if let Err(e) = server.remove::<Self, _>(&self.handle).await {
            log::debug!("session {} already gone: {e}", self.handle);
        }
        // Dropping the capture engine takes the barriers down and joins its thread.
        if let Some(state) = state {
            unblock(move || drop(state)).await;
        }
    }

    #[zbus(property, name = "version")]
    fn version(&self) -> u32 {
        1
    }

    #[zbus(signal)]
    async fn closed(emitter: &SignalEmitter<'_>) -> zbus::Result<()>;
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(id: Option<u32>, position: Option<(i32, i32, i32, i32)>) -> Dict {
        let mut dict = Dict::new();
        if let Some(id) = id {
            dict.insert("barrier_id".into(), wire(id));
        }
        if let Some(position) = position {
            dict.insert("position".into(), wire(position));
        }
        dict
    }

    fn zone(x: i32, y: i32, width: u32, height: u32) -> Zone {
        Zone {
            output: "HEADLESS-1".into(),
            x,
            y,
            width,
            height,
        }
    }

    fn restore_options(data: OwnedVariant) -> Dict {
        Dict::from([("restore_data".into(), data)])
    }

    #[test]
    fn a_barrier_needs_an_id_and_a_position() {
        assert_eq!(
            barrier_of(&entry(Some(3), Some((0, 0, 0, 719)))),
            Ok(Barrier {
                id: 3,
                x1: 0,
                y1: 0,
                x2: 0,
                y2: 719
            })
        );
        assert_eq!(barrier_of(&entry(None, Some((0, 0, 0, 1)))), Err(0));
        assert_eq!(barrier_of(&entry(Some(7), None)), Err(7));
    }

    #[test]
    fn barriers_against_an_outdated_zone_set_all_fail_and_change_nothing() {
        let zones = ZoneSet::new(vec![zone(0, 0, 1280, 720)]);
        let entries = [
            entry(Some(1), Some((1280, 0, 1280, 719))),
            entry(Some(2), None),
        ];
        let outdated = plan(&entries, zones.serial() + 1, &zones);
        assert_eq!(outdated.strips, None);
        assert_eq!(outdated.failed, [2, 1]);

        let current = plan(&entries, zones.serial(), &zones);
        assert_eq!(current.failed, [2]);
        assert_eq!(current.strips.map(|s| s.len()), Some(1));
    }

    #[test]
    fn a_barrier_off_the_layout_fails_alone() {
        let zones = ZoneSet::new(vec![zone(0, 0, 1280, 720)]);
        let entries = [
            entry(Some(1), Some((1280, 0, 1280, 719))),
            entry(Some(2), Some((500, 100, 500, 600))),
        ];
        let planned = plan(&entries, zones.serial(), &zones);
        assert_eq!(planned.failed, [2]);
        assert_eq!(planned.strips.map(|s| s.len()), Some(1));
    }

    #[test]
    fn an_activation_names_its_barrier_and_a_deactivation_does_not() {
        let activated = activation_options(4, (1.0, 2.0), Some(9));
        assert_eq!(
            u32::try_from(activated["activation_id"].clone()).ok(),
            Some(4)
        );
        assert_eq!(u32::try_from(activated["barrier_id"].clone()).ok(), Some(9));
        let deactivated = activation_options(4, (1.0, 2.0), None);
        assert!(!deactivated.contains_key("barrier_id"));
        assert_eq!(
            <(f64, f64)>::try_from(deactivated["cursor_position"].clone()).ok(),
            Some((1.0, 2.0))
        );
    }

    #[test]
    fn restore_data_gives_back_what_was_allowed() {
        let data = encode_restore(KEYBOARD | POINTER).unwrap();
        assert_eq!(decode_restore(&data), Some(KEYBOARD | POINTER));
        // On the wire it is the `(suv)` the frontend stores.
        assert_eq!(Variant::from(data).value_signature().to_string(), "(suv)");
    }

    #[test]
    fn restore_data_of_another_vendor_or_version_is_ignored() {
        for (vendor, version) in [("KDE", RESTORE_VERSION), (RESTORE_PROVIDER, 99)] {
            let data = Structure::builder()
                .add_field(vendor.to_string())
                .add_field(version)
                .append_field(Variant::Variant(Box::new(Variant::from(KEYBOARD))))
                .build()
                .unwrap();
            let data: OwnedVariant = Variant::Structure(data).try_into().unwrap();
            assert_eq!(decode_restore(&data), None, "{vendor} {version}");
        }
        assert_eq!(decode_restore(&wire(3u32)), None);
    }

    #[test]
    fn restore_skips_the_dialog_only_when_it_covers_the_request() {
        let both = restore_options(encode_restore(KEYBOARD | POINTER).unwrap());
        assert!(restored(&both, KEYBOARD | POINTER));
        assert!(restored(&both, POINTER), "a part of what was allowed");

        let keyboard = restore_options(encode_restore(KEYBOARD).unwrap());
        assert!(restored(&keyboard, KEYBOARD));
        assert!(
            !restored(&keyboard, KEYBOARD | POINTER),
            "more than was allowed asks again"
        );
        assert!(!restored(&Dict::new(), KEYBOARD), "nothing to restore");
        assert!(!restored(&restore_options(wire(3u32)), KEYBOARD));
    }

    #[test]
    fn barriers_beyond_the_cap_fail_without_being_placed() {
        let zones = ZoneSet::new(vec![zone(0, 0, 1280, 720)]);
        let total = MAX_BARRIERS as u32 + 6;
        let entries: Vec<Dict> = (1..=total)
            .map(|id| entry(Some(id), Some((1280, 0, 1280, 719))))
            .collect();
        let planned = plan(&entries, zones.serial(), &zones);
        let strips = planned.strips.expect("the zone set is current");
        assert_eq!(strips.len(), MAX_BARRIERS);
        let expected: Vec<u32> = (MAX_BARRIERS as u32 + 1..=total).collect();
        assert_eq!(planned.failed, expected);
    }

    #[test]
    fn a_session_the_compositor_lost_tells_the_frontend_and_leaves_the_bus() {
        let (near, far) = std::os::unix::net::UnixStream::pair().expect("a socket pair");
        let handle = OwnedObjectPath::try_from("/org/freedesktop/portal/desktop/session/test/gone")
            .expect("a path");
        block_on(async {
            let (portal, frontend) = futures::try_join!(
                zbus::connection::Builder::unix_stream(near)
                    .server(zbus::Guid::generate())
                    .p2p()
                    .build(),
                zbus::connection::Builder::unix_stream(far).p2p().build(),
            )
            .expect("peers");
            let sessions = Sessions::default();
            let object = Session {
                handle: handle.clone(),
                sessions: sessions.clone(),
            };
            portal
                .object_server()
                .at(&handle, object)
                .await
                .expect("the session is exported");
            let mut messages = zbus::MessageStream::from(&frontend);

            end_session(&portal, &sessions, &handle).await;

            let closed = loop {
                let message = messages.next().await.expect("a message").expect("readable");
                if message
                    .header()
                    .member()
                    .is_some_and(|m| m.as_str() == "Closed")
                {
                    break message;
                }
            };
            assert_eq!(
                closed.header().interface().map(|i| i.as_str()),
                Some("org.freedesktop.impl.portal.Session")
            );
            assert_eq!(
                closed.header().path().map(|p| p.as_str()),
                Some(handle.as_str())
            );
            let again = frontend
                .call_method(
                    None::<&str>,
                    &handle,
                    Some("org.freedesktop.impl.portal.Session"),
                    "Close",
                    &(),
                )
                .await;
            assert!(again.is_err(), "the session is no longer exported");
        });
    }
}
