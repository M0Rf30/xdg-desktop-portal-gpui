//! `org.freedesktop.impl.portal.Inhibit`: keeps the session from idling, suspending or
//! shutting down while an app asks, and tells monitoring apps about the screen lock and
//! the end of the session.
//!
//! * Idle goes to the compositor's `org.freedesktop.ScreenSaver` (niri keeps the screen on
//!   while the cookie is held). Without that service the idle daemons of wlroots-style
//!   compositors (swayidle, ...) only listen to `zwp_idle_inhibit_manager_v1`, so one
//!   process-wide inhibitor on an invisible layer surface is held while any app inhibits
//!   idle ([`crate::idle_inhibit`]), next to logind's `idle` lock, which hypridle honours.
//!   Without the Wayland protocols only the logind lock remains.
//! * Suspend and logout are logind `block` inhibitors (`sleep` and `shutdown`), held as the
//!   file descriptor logind returns. logind has no "switch user" lock, so that flag is
//!   accepted and holds nothing.
//! * A monitor session reports `screensaver-active` from the session's `LockedHint` and
//!   `session-state` from `PrepareForShutdown`: `query-end` while shutdown starts (apps get
//!   a second to answer `QueryEndResponse`, backed by a logind `delay` lock), then `ending`.
//!
//! Everything an app holds is released when its Request or Session is closed, or when the
//! frontend that asked vanishes from the bus.

use std::{
    collections::HashMap,
    sync::{Arc, Mutex, MutexGuard, OnceLock},
    time::Duration,
};

use futures::{
    StreamExt,
    channel::mpsc,
    executor::block_on,
    lock::Mutex as AsyncMutex,
    stream::{self, BoxStream},
};
use zbus::{
    Connection, OwnedFd, OwnedObjectPath, OwnedVariant, Proxy, Variant,
    fdo::{self, DBusProxy},
    message::Header,
    object_server::SignalEmitter,
};

use crate::{
    OBJECT_PATH,
    bridge::{Ui, unblock},
    desktop,
    request::{self, Results, SUCCESS},
};

const SCREENSAVER: &str = "org.freedesktop.ScreenSaver";
const SCREENSAVER_PATH: &str = "/org/freedesktop/ScreenSaver";
const LOGIND: &str = "org.freedesktop.login1";
const LOGIND_PATH: &str = "/org/freedesktop/login1";
const MANAGER: &str = "org.freedesktop.login1.Manager";
const LOGIND_SESSION: &str = "org.freedesktop.login1.Session";
const LOGIND_USER: &str = "org.freedesktop.login1.User";

const LOGOUT: u32 = 1;
const IDLE: u32 = 8;
const SUSPEND: u32 = 4;

/// Who the delay lock is held by.
const WHO: &str = "xdg-desktop-portal-gpui";
/// How long apps get to answer a `query-end` state, per the interface documentation.
const QUERY_END_GRACE: Duration = Duration::from_secs(1);
/// Pause before the first `StateChanged`, so the frontend has registered the session.
const FIRST_STATE_DELAY: Duration = Duration::from_millis(150);

/// Session states of `StateChanged`.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    Running = 1,
    QueryEnd = 2,
    Ending = 3,
}

/// What one `Inhibit` call holds.
#[derive(Default)]
struct Held {
    /// `org.freedesktop.ScreenSaver` cookie.
    cookie: Option<u32>,
    /// Share of the process-wide Wayland idle inhibitor; released on drop.
    wayland: Option<crate::idle_inhibit::Lease>,
    /// logind inhibitor; the lock lasts as long as the descriptor is open.
    lock: Option<OwnedFd>,
}

struct Inhibition {
    sender: String,
    held: Held,
}

struct MonitorSession {
    sender: String,
    answered: bool,
}

struct State {
    inhibitions: HashMap<OwnedObjectPath, Inhibition>,
    sessions: HashMap<OwnedObjectPath, MonitorSession>,
    locked: bool,
    phase: Phase,
}

/// Messages to the logind monitor thread.
enum Command {
    SessionsChanged,
    Answered,
    GraceOver(u64),
}

/// What the logind monitor reacts to.
enum Event {
    Command(Command),
    Locked(bool),
    Shutdown(bool),
}

/// State shared by the interface, the Request and Session objects, and the threads.
struct Hub {
    connection: Connection,
    system: AsyncMutex<Option<Connection>>,
    state: Mutex<State>,
    monitor: OnceLock<mpsc::UnboundedSender<Command>>,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn failed(e: impl std::fmt::Display) -> fdo::Error {
    fdo::Error::Failed(e.to_string())
}

impl Hub {
    /// Creates the hub and starts watching the bus for callers that vanish.
    fn new(connection: &Connection) -> Arc<Self> {
        let hub = Arc::new(Self {
            connection: connection.clone(),
            system: AsyncMutex::new(None),
            state: Mutex::new(State {
                inhibitions: HashMap::new(),
                sessions: HashMap::new(),
                locked: false,
                phase: Phase::Running,
            }),
            monitor: OnceLock::new(),
        });
        let watcher = hub.clone();
        let spawned = std::thread::Builder::new()
            .name("inhibit-owners".into())
            .spawn(move || {
                if let Err(e) = block_on(watch_owners(watcher)) {
                    log::warn!("cannot watch bus names: {e}");
                }
            });
        if let Err(e) = spawned {
            log::warn!("cannot start the bus name watcher: {e}");
        }
        hub
    }

    async fn system(&self) -> zbus::Result<Connection> {
        let mut system = self.system.lock().await;
        if let Some(connection) = system.as_ref() {
            return Ok(connection.clone());
        }
        let connection = Connection::system().await?;
        *system = Some(connection.clone());
        Ok(connection)
    }

    /// Takes a logind inhibitor and returns its descriptor.
    async fn logind_inhibit(
        &self,
        what: &str,
        who: &str,
        why: &str,
        mode: &str,
    ) -> zbus::Result<OwnedFd> {
        let system = self.system().await?;
        let manager = Proxy::new(&system, LOGIND, LOGIND_PATH, MANAGER).await?;
        manager.call("Inhibit", &(what, who, why, mode)).await
    }

    async fn screensaver(&self) -> zbus::Result<Proxy<'_>> {
        Proxy::new(&self.connection, SCREENSAVER, SCREENSAVER_PATH, SCREENSAVER).await
    }

    /// Takes what `flags` ask for. Fails only when nothing that was asked for could be held.
    async fn acquire(&self, flags: u32, who: &str, why: &str) -> Result<Held, String> {
        let mut held = Held::default();
        let mut what = Vec::new();
        let mut failures = Vec::new();
        if flags & IDLE != 0 {
            let cookie: zbus::Result<u32> =
                async { self.screensaver().await?.call("Inhibit", &(who, why)).await }.await;
            match cookie {
                Ok(cookie) => held.cookie = Some(cookie),
                Err(e) => {
                    let wayland = crate::bridge::unblock(crate::idle_inhibit::acquire).await;
                    static ANNOUNCED: std::sync::Once = std::sync::Once::new();
                    match wayland {
                        Ok(lease) => {
                            ANNOUNCED.call_once(|| {
                                log::info!(
                                    "no screensaver service ({e}); inhibiting idle through \
                                     zwp_idle_inhibit_manager_v1 and a logind idle lock"
                                );
                            });
                            held.wayland = Some(lease);
                        }
                        Err(why) => ANNOUNCED.call_once(|| {
                            log::info!(
                                "no screensaver service ({e}) and no Wayland idle inhibitor \
                                 ({why}); using a logind idle lock"
                            );
                        }),
                    }
                    what.push("idle");
                }
            }
        }
        if flags & SUSPEND != 0 {
            what.push("sleep");
        }
        if flags & LOGOUT != 0 {
            what.push("shutdown");
        }
        if !what.is_empty() {
            match self
                .logind_inhibit(&what.join(":"), who, why, "block")
                .await
            {
                Ok(fd) => held.lock = Some(fd),
                Err(e) => failures.push(format!("logind: {e}")),
            }
        }
        let wanted = flags & (LOGOUT | SUSPEND | IDLE) != 0;
        if wanted && held.cookie.is_none() && held.lock.is_none() && held.wayland.is_none() {
            return Err(failures.join("; "));
        }
        for failure in failures {
            log::warn!("part of the inhibition failed: {failure}");
        }
        Ok(held)
    }

    async fn release(&self, held: Held) {
        drop(held.lock);
        drop(held.wayland);
        if let Some(cookie) = held.cookie {
            let released: zbus::Result<()> =
                async { self.screensaver().await?.call("UnInhibit", &cookie).await }.await;
            if let Err(e) = released {
                log::warn!("cannot release screensaver inhibitor {cookie}: {e}");
            }
        }
    }

    /// Ends the inhibition behind `handle` (Request closed, or its caller gone).
    async fn close_inhibition(&self, handle: &OwnedObjectPath) {
        let inhibition = lock(&self.state).inhibitions.remove(handle);
        if let Some(inhibition) = inhibition {
            self.release(inhibition.held).await;
        }
        if let Err(e) = self
            .connection
            .object_server()
            .remove::<Request, _>(handle)
            .await
        {
            log::debug!("request {handle} already gone: {e}");
        }
    }

    async fn close_session(&self, handle: &OwnedObjectPath) {
        let removed = lock(&self.state).sessions.remove(handle).is_some();
        if !removed {
            return;
        }
        match SignalEmitter::new(&self.connection, handle.as_str()) {
            Ok(emitter) => {
                if let Err(e) = Session::closed(&emitter).await {
                    log::debug!("cannot send Closed for {handle}: {e}");
                }
            }
            Err(e) => log::debug!("bad session path {handle}: {e}"),
        }
        if let Err(e) = self
            .connection
            .object_server()
            .remove::<Session, _>(handle)
            .await
        {
            log::debug!("session {handle} already gone: {e}");
        }
        self.tell_monitor(Command::SessionsChanged);
    }

    /// Releases everything `sender` holds.
    async fn release_sender(&self, sender: &str) {
        let (inhibitions, sessions) = {
            let state = lock(&self.state);
            (
                state
                    .inhibitions
                    .iter()
                    .filter(|(_, i)| i.sender == sender)
                    .map(|(h, _)| h.clone())
                    .collect::<Vec<_>>(),
                state
                    .sessions
                    .iter()
                    .filter(|(_, s)| s.sender == sender)
                    .map(|(h, _)| h.clone())
                    .collect::<Vec<_>>(),
            )
        };
        for handle in inhibitions {
            self.close_inhibition(&handle).await;
        }
        for handle in sessions {
            self.close_session(&handle).await;
        }
    }

    fn tell_monitor(&self, command: Command) {
        if let Some(monitor) = self.monitor.get() {
            let _ = monitor.unbounded_send(command);
        }
    }

    /// Starts the logind monitor on first use.
    fn start_monitor(self: &Arc<Self>) {
        self.monitor.get_or_init(|| {
            let (tx, rx) = mpsc::unbounded();
            let hub = self.clone();
            let timers = tx.clone();
            let spawned = std::thread::Builder::new()
                .name("inhibit-logind".into())
                .spawn(move || {
                    if let Err(e) = block_on(monitor(hub, rx, timers)) {
                        log::warn!("session monitoring stopped: {e}");
                    }
                });
            if let Err(e) = spawned {
                log::warn!("cannot start the session monitor: {e}");
            }
            tx
        });
    }

    /// Sends the current state to `handles`.
    async fn send_state(&self, handles: &[OwnedObjectPath]) {
        let (locked, phase) = {
            let state = lock(&self.state);
            (state.locked, state.phase)
        };
        let emitter = match SignalEmitter::new(&self.connection, OBJECT_PATH) {
            Ok(emitter) => emitter,
            Err(e) => return log::warn!("cannot emit StateChanged: {e}"),
        };
        for handle in handles {
            let state: HashMap<String, OwnedVariant> = [
                ("screensaver-active", Variant::Bool(locked)),
                ("session-state", Variant::U32(phase as u32)),
            ]
            .into_iter()
            .filter_map(|(k, v)| Some((k.to_owned(), OwnedVariant::try_from(v).ok()?)))
            .collect();
            if let Err(e) = Portal::state_changed(&emitter, handle, &state).await {
                log::warn!("cannot send StateChanged for {handle}: {e}");
            }
        }
    }

    async fn broadcast(&self) {
        let handles: Vec<_> = lock(&self.state).sessions.keys().cloned().collect();
        self.send_state(&handles).await;
    }
}

/// Releases what a caller holds when it drops off the bus.
async fn watch_owners(hub: Arc<Hub>) -> zbus::Result<()> {
    let dbus = DBusProxy::new(&hub.connection).await?;
    let mut changes = dbus.receive_name_owner_changed().await?;
    while let Some(change) = changes.next().await {
        let Ok(args) = change.args() else { continue };
        if args.new_owner().is_none()
            && let zbus::names::BusName::Unique(name) = args.name()
        {
            hub.release_sender(name.as_str()).await;
        }
    }
    Ok(())
}

/// The logind session of this user: the one of this process, else the user's display session.
async fn find_session(system: &Connection, manager: &Proxy<'_>) -> Option<OwnedObjectPath> {
    let by_pid: zbus::Result<OwnedObjectPath> =
        manager.call("GetSessionByPID", &std::process::id()).await;
    if let Ok(path) = by_pid {
        return Some(path);
    }
    let uid = nix::unistd::getuid().as_raw();
    let user: OwnedObjectPath = manager.call("GetUser", &uid).await.ok()?;
    let user = Proxy::new(system, LOGIND, user, LOGIND_USER).await.ok()?;
    let (_id, path): (String, OwnedObjectPath) = user.get_property("Display").await.ok()?;
    Some(path)
}

/// Follows the screen lock and the end of the session, for as long as the process lives.
async fn monitor(
    hub: Arc<Hub>,
    commands: mpsc::UnboundedReceiver<Command>,
    timers: mpsc::UnboundedSender<Command>,
) -> zbus::Result<()> {
    let system = hub.system().await?;
    let manager = Proxy::new(&system, LOGIND, LOGIND_PATH, MANAGER).await?;

    let shutdown: BoxStream<Event> = manager
        .receive_signal("PrepareForShutdown")
        .await?
        .filter_map(|m| async move { m.body().deserialize::<bool>().ok().map(Event::Shutdown) })
        .boxed();
    let mut sources = vec![commands.map(Event::Command).boxed(), shutdown];

    match find_session(&system, &manager).await {
        Some(path) => {
            let session = Proxy::new(&system, LOGIND, path, LOGIND_SESSION).await?;
            let locked: bool = session.get_property("LockedHint").await.unwrap_or(false);
            lock(&hub.state).locked = locked;
            let changes = session
                .receive_property_changed::<bool>("LockedHint")
                .await
                .filter_map(|c| async move { c.get().await.ok().map(Event::Locked) })
                .boxed();
            // The proxy has to outlive its property stream.
            sources.push(changes);
            run_monitor(
                &hub,
                &manager,
                &timers,
                stream::select_all(sources),
                Some(session),
            )
            .await
        }
        None => {
            log::info!("no logind session found; the screen lock is not monitored");
            run_monitor(&hub, &manager, &timers, stream::select_all(sources), None).await
        }
    }
}

async fn run_monitor(
    hub: &Arc<Hub>,
    manager: &Proxy<'_>,
    timers: &mpsc::UnboundedSender<Command>,
    mut events: impl futures::Stream<Item = Event> + Unpin,
    _session: Option<Proxy<'_>>,
) -> zbus::Result<()> {
    let mut delay: Option<OwnedFd> = None;
    let mut generation = 0u64;
    while let Some(event) = events.next().await {
        match event {
            Event::Locked(locked) => {
                let changed = std::mem::replace(&mut lock(&hub.state).locked, locked) != locked;
                if changed {
                    hub.broadcast().await;
                }
            }
            Event::Shutdown(true) => {
                generation += 1;
                {
                    let mut state = lock(&hub.state);
                    state.phase = Phase::QueryEnd;
                    for session in state.sessions.values_mut() {
                        session.answered = false;
                    }
                }
                hub.broadcast().await;
                let timers = timers.clone();
                let g = generation;
                std::thread::spawn(move || {
                    std::thread::sleep(QUERY_END_GRACE);
                    let _ = timers.unbounded_send(Command::GraceOver(g));
                });
            }
            Event::Shutdown(false) => {
                generation += 1;
                lock(&hub.state).phase = Phase::Running;
                hub.broadcast().await;
            }
            Event::Command(Command::GraceOver(g))
                if g != generation || lock(&hub.state).phase != Phase::QueryEnd =>
            {
                continue;
            }
            Event::Command(Command::GraceOver(_)) => finish(hub, &mut delay).await,
            Event::Command(Command::Answered) => {
                let done = {
                    let state = lock(&hub.state);
                    state.phase == Phase::QueryEnd && state.sessions.values().all(|s| s.answered)
                };
                if done {
                    finish(hub, &mut delay).await;
                }
            }
            Event::Command(Command::SessionsChanged) => {}
        }
        let want = {
            let state = lock(&hub.state);
            !state.sessions.is_empty() && state.phase != Phase::Ending
        };
        if want && delay.is_none() {
            let held: zbus::Result<OwnedFd> = manager
                .call(
                    "Inhibit",
                    &(
                        "shutdown",
                        WHO,
                        &rust_i18n::t!("inhibit.shutdown_reason"),
                        "delay",
                    ),
                )
                .await;
            match held {
                Ok(fd) => delay = Some(fd),
                Err(e) => log::warn!("cannot take the shutdown delay lock: {e}"),
            }
        } else if !want {
            delay = None;
        }
    }
    Ok(())
}

/// Tells monitors the session is ending and lets shutdown go on.
async fn finish(hub: &Hub, delay: &mut Option<OwnedFd>) {
    lock(&hub.state).phase = Phase::Ending;
    hub.broadcast().await;
    *delay = None;
}

/// The Request object of an inhibition; closing it ends the inhibition.
struct Request {
    hub: Arc<Hub>,
    handle: OwnedObjectPath,
}

#[zbus::interface(name = "org.freedesktop.impl.portal.Request")]
impl Request {
    async fn close(&self) {
        self.hub.close_inhibition(&self.handle).await;
    }
}

/// A monitoring session.
struct Session {
    hub: Arc<Hub>,
    handle: OwnedObjectPath,
}

#[zbus::interface(name = "org.freedesktop.impl.portal.Session")]
impl Session {
    async fn close(&self) {
        self.hub.close_session(&self.handle).await;
    }

    #[zbus(signal)]
    async fn closed(emitter: &SignalEmitter<'_>) -> zbus::Result<()>;

    #[zbus(property, name = "version")]
    fn version(&self) -> u32 {
        1
    }
}

pub struct Portal {
    hub: OnceLock<Arc<Hub>>,
}

impl Portal {
    pub fn new(_ui: Ui) -> Self {
        Self {
            hub: OnceLock::new(),
        }
    }

    fn hub(&self, connection: &Connection) -> &Arc<Hub> {
        self.hub.get_or_init(|| Hub::new(connection))
    }
}

#[zbus::interface(name = "org.freedesktop.impl.portal.Inhibit")]
impl Portal {
    #[allow(clippy::too_many_arguments)]
    async fn inhibit(
        &self,
        #[zbus(connection)] connection: &Connection,
        #[zbus(header)] header: Header<'_>,
        handle: OwnedObjectPath,
        app_id: String,
        _window: String,
        flags: u32,
        options: HashMap<String, OwnedVariant>,
    ) -> fdo::Result<()> {
        let hub = self.hub(connection).clone();
        let sender = header.sender().map(|s| s.to_string()).unwrap_or_default();
        let reason = options
            .get("reason")
            .and_then(|v| String::try_from(v.try_clone().ok()?).ok())
            .filter(|r| !r.is_empty())
            .unwrap_or_else(|| rust_i18n::t!("inhibit.default_reason").into_owned());
        let who = if app_id.is_empty() {
            rust_i18n::t!("inhibit.application").into_owned()
        } else {
            unblock(move || desktop::app_info(&app_id).name).await
        };

        // Registered before anything is taken, so a Close that arrives meanwhile finds it.
        {
            let mut state = lock(&hub.state);
            // A reused handle must not displace another request's inhibition.
            if state.inhibitions.contains_key(&handle) {
                return Err(failed(format!("request {handle} already exists")));
            }
            state.inhibitions.insert(
                handle.clone(),
                Inhibition {
                    sender,
                    held: Held::default(),
                },
            );
        }
        let request = Request {
            hub: hub.clone(),
            handle: handle.clone(),
        };
        match connection.object_server().at(&handle, request).await {
            Ok(None) => {}
            Ok(Some(_)) => {
                lock(&hub.state).inhibitions.remove(&handle);
                return Err(failed(format!("request {handle} already exists")));
            }
            Err(e) => {
                lock(&hub.state).inhibitions.remove(&handle);
                return Err(failed(format!("cannot export request {handle}: {e}")));
            }
        }

        let held = match hub.acquire(flags, &who, &reason).await {
            Ok(held) => held,
            Err(e) => {
                hub.close_inhibition(&handle).await;
                return Err(failed(e));
            }
        };
        let stored = {
            let mut state = lock(&hub.state);
            match state.inhibitions.get_mut(&handle) {
                Some(inhibition) => {
                    inhibition.held = held;
                    None
                }
                None => Some(held),
            }
        };
        if let Some(held) = stored {
            hub.release(held).await;
        }
        Ok(())
    }

    async fn create_monitor(
        &self,
        #[zbus(connection)] connection: &Connection,
        #[zbus(header)] header: Header<'_>,
        handle: OwnedObjectPath,
        session_handle: OwnedObjectPath,
        _app_id: String,
        _window: String,
    ) -> u32 {
        let hub = self.hub(connection).clone();
        let sender = header.sender().map(|s| s.to_string()).unwrap_or_default();
        let (response, _) = request::run(connection, handle, async {
            {
                let mut state = lock(&hub.state);
                // A reused handle must not displace another monitor's session.
                if state.sessions.contains_key(&session_handle) {
                    log::warn!("session {session_handle} already exists");
                    return request::failed();
                }
                state.sessions.insert(
                    session_handle.clone(),
                    MonitorSession {
                        sender,
                        answered: false,
                    },
                );
            }
            let session = Session {
                hub: hub.clone(),
                handle: session_handle.clone(),
            };
            match hub
                .connection
                .object_server()
                .at(&session_handle, session)
                .await
            {
                Ok(None) => {}
                Ok(Some(_)) => {
                    log::warn!("session {session_handle} already exported");
                    lock(&hub.state).sessions.remove(&session_handle);
                    return request::failed();
                }
                Err(e) => {
                    log::warn!("cannot export session {session_handle}: {e}");
                    lock(&hub.state).sessions.remove(&session_handle);
                    return request::failed();
                }
            }
            hub.start_monitor();
            hub.tell_monitor(Command::SessionsChanged);

            let first = hub.clone();
            let handle = session_handle.clone();
            std::thread::spawn(move || {
                std::thread::sleep(FIRST_STATE_DELAY);
                block_on(first.send_state(&[handle]));
            });
            (SUCCESS, Results::new())
        })
        .await;
        response
    }

    async fn query_end_response(
        &self,
        #[zbus(connection)] connection: &Connection,
        session_handle: OwnedObjectPath,
    ) {
        let hub = self.hub(connection);
        if let Some(session) = lock(&hub.state).sessions.get_mut(&session_handle) {
            session.answered = true;
        }
        hub.tell_monitor(Command::Answered);
    }

    #[zbus(signal)]
    async fn state_changed(
        emitter: &SignalEmitter<'_>,
        session_handle: &OwnedObjectPath,
        state: &HashMap<String, OwnedVariant>,
    ) -> zbus::Result<()>;
}
