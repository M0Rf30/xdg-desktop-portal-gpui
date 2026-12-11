//! The compositor's clipboard, through the data-control protocol (`ext_data_control_v1`, or
//! `zwlr_data_control_v1` where that is all the compositor has).
//!
//! A [`Clipboard`] is one Wayland connection with its own thread, bound to the seat's
//! selection. The portal makes one per remote-desktop session whose user shared the
//! clipboard, so closing the session (dropping it) gives up the selection the session owned
//! and nothing of it outlives the session.
//!
//! # Both directions
//!
//! * Reading: the thread follows the selection. [`Clipboard::selection_read`] asks its
//!   current owner for a mime type and returns the read end of a pipe.
//! * Owning: [`Clipboard::set_selection`] offers mime types without data. When another
//!   Wayland client pastes, the compositor asks for one type; that becomes an
//!   [`Event::Transfer`] with a serial, and [`Clipboard::selection_write`] later hands the
//!   write end the client gave us to whoever holds the data. A request nobody answers is
//!   closed after [`ANSWER_TIMEOUT`], which the pasting client sees as an empty paste
//!   instead of hanging.
//!
//! Selection changes arrive as [`Event::OwnerChanged`]. Methods that wait for the Wayland
//! thread are async, so they never block the bus executor; [`Clipboard::connect`] and
//! [`available`] block on Wayland round trips and belong in [`crate::bridge::unblock`].
//!
//! # Who owns the selection
//!
//! Only the compositor knows, and it tells the owner by cancelling its source. Selection
//! events are not enough: one can still be in flight from before the session claimed the
//! selection, and the compositor may or may not echo the session's own claim back, possibly
//! after the session has already moved on. So the session owns the selection from
//! `set_selection` until its source is cancelled or it gives it up itself. A `wl_display.sync`
//! after each claim marks when the compositor has caught up with it, and a selection event
//! offering what a claim did, before that, is the claim's echo and not news. Other selection
//! events seen while owning only keep the offer for reading afterwards. [`Tracker`] holds
//! that logic without any Wayland in it.

use std::{
    collections::HashMap,
    fmt, io,
    os::fd::{AsFd, OwnedFd},
    sync::{Mutex, mpsc},
    time::{Duration, Instant},
};

use calloop::{
    EventLoop,
    channel::{self, Channel, Event as ChannelEvent, Sender},
};
use calloop_wayland_source::WaylandSource;
use futures::channel::{mpsc as events_channel, oneshot};
use wayland_client::{
    Connection, Dispatch, EventQueue, Proxy, QueueHandle, delegate_noop, event_created_child,
    globals::{GlobalList, GlobalListContents, registry_queue_init},
    protocol::{
        wl_callback::{self, WlCallback},
        wl_display::WlDisplay,
        wl_registry::WlRegistry,
        wl_seat::WlSeat,
    },
};
use wayland_protocols::ext::data_control::v1::client::{
    ext_data_control_device_v1::{self, ExtDataControlDeviceV1},
    ext_data_control_manager_v1::ExtDataControlManagerV1,
    ext_data_control_offer_v1::{self, ExtDataControlOfferV1},
    ext_data_control_source_v1::{self, ExtDataControlSourceV1},
};
use wayland_protocols_wlr::data_control::v1::client::{
    zwlr_data_control_device_v1::{self, ZwlrDataControlDeviceV1},
    zwlr_data_control_manager_v1::ZwlrDataControlManagerV1,
    zwlr_data_control_offer_v1::{self, ZwlrDataControlOfferV1},
    zwlr_data_control_source_v1::{self, ZwlrDataControlSourceV1},
};

/// How long a paste may wait for the session to answer its [`Event::Transfer`].
pub const ANSWER_TIMEOUT: Duration = Duration::from_secs(15);

/// Why the clipboard could not do what was asked.
#[derive(Debug)]
pub struct Error(String);

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Error {}

fn error(what: &str, why: impl fmt::Display) -> Error {
    Error(format!("{what}: {why}"))
}

/// A change of the selection's owner, as the portal reports it.
#[derive(Clone, Debug, PartialEq)]
pub struct Announcement {
    /// What the selection can be read as.
    pub mime_types: Vec<String>,
    /// Whether the session is the one that set it.
    pub session_is_owner: bool,
}

/// What the clipboard tells its session.
#[derive(Debug, PartialEq)]
pub enum Event {
    OwnerChanged(Announcement),
    /// Another client pastes the session's selection as `mime_type`: answer with
    /// [`Clipboard::selection_write`] for `serial`, then [`Clipboard::selection_write_done`].
    Transfer {
        mime_type: String,
        serial: u32,
    },
}

// Mime types

/// `mime_types` without empty entries and repeats, in the order given.
fn unique(mime_types: Vec<String>) -> Vec<String> {
    let mut seen = std::collections::HashSet::new();
    mime_types
        .into_iter()
        .filter(|mime| !mime.is_empty() && seen.insert(mime.clone()))
        .collect()
}

/// How the same text goes by in each clipboard's vocabulary, best first. Apps ask for
/// whichever they know (Wayland clients `text/plain;charset=utf-8`, X11 ones through
/// Xwayland `UTF8_STRING`), and a source usually offers only one.
///
/// Not `STRING` or `COMPOUND_TEXT`: those are Latin-1 and an encoding of their own, and
/// handing UTF-8 over for them would garble it.
const UTF8_TEXT: [&str; 4] = [
    "text/plain;charset=utf-8",
    "text/plain;charset=utf8",
    "UTF8_STRING",
    "text/plain",
];

/// A mime type with the differences that do not matter removed: case and blanks.
fn key(mime: &str) -> String {
    mime.chars()
        .filter(|c| !c.is_whitespace())
        .collect::<String>()
        .to_ascii_lowercase()
}

/// The offered type to ask for when the reader wants `wanted`: that very type, or for UTF-8
/// text any other way the selection spells it. `None` when the selection cannot be read
/// as `wanted`.
fn negotiate<'a>(offered: &'a [String], wanted: &str) -> Option<&'a str> {
    let wanted = key(wanted);
    let exact = offered.iter().find(|mime| key(mime) == wanted);
    if exact.is_some() {
        return exact.map(String::as_str);
    }
    if !UTF8_TEXT.iter().any(|text| key(text) == wanted) {
        return None;
    }
    UTF8_TEXT
        .iter()
        .find_map(|text| offered.iter().find(|mime| key(mime) == key(text)))
        .map(String::as_str)
}

/// Whether two lists name the same types, whatever the order.
fn same_types(a: &[String], b: &[String]) -> bool {
    let sorted = |list: &[String]| {
        let mut list: Vec<_> = list.iter().map(|m| key(m)).collect();
        list.sort();
        list.dedup();
        list
    };
    sorted(a) == sorted(b)
}

// Ownership

/// What the session offers the selection as.
struct Own {
    /// Tells its source's events apart from those of one it replaced.
    source: u64,
    mime_types: Vec<String>,
}

/// Who owns the selection and what has been announced about it.
#[derive(Default)]
struct Tracker {
    own: Option<Own>,
    /// What the compositor said the selection holds since the session last set or unset it,
    /// other than the session's own claim; `None` while it has said nothing.
    seen: Option<Vec<String>>,
    /// The claims the compositor may still hand back as `selection` events: the claim's
    /// source and what it offered. They go once the compositor has caught up with the claim.
    echoes: Vec<(u64, Vec<String>)>,
    announced: Option<Announcement>,
}

impl Tracker {
    fn owns(&self) -> bool {
        self.own.is_some()
    }

    /// Whether `mime_type` is one source `source` offers.
    fn serves(&self, source: u64, mime_type: &str) -> bool {
        self.own.as_ref().is_some_and(|own| {
            own.source == source && own.mime_types.iter().any(|m| m == mime_type)
        })
    }

    /// Announces a change, unless that is what was announced last.
    fn announce(
        &mut self,
        mime_types: Vec<String>,
        session_is_owner: bool,
    ) -> Option<Announcement> {
        let announcement = Announcement {
            mime_types,
            session_is_owner,
        };
        if self.announced.as_ref() == Some(&announcement) {
            return None;
        }
        self.announced = Some(announcement.clone());
        Some(announcement)
    }

    /// The session set the selection from `source`.
    fn claim(&mut self, source: u64, mime_types: Vec<String>) -> Option<Announcement> {
        self.own = Some(Own {
            source,
            mime_types: mime_types.clone(),
        });
        // Whatever was selected before is gone.
        self.seen = None;
        self.echoes.push((source, mime_types.clone()));
        self.announce(mime_types, true)
    }

    /// The session unset its selection.
    fn release(&mut self) -> Option<Announcement> {
        self.own = None;
        self.seen = Some(Vec::new());
        self.announce(Vec::new(), false)
    }

    /// The compositor has handled everything up to the claim of `source`; any echo of it
    /// would have come by now.
    fn settled(&mut self, source: u64) {
        self.echoes.retain(|(claim, _)| *claim != source);
    }

    /// The compositor cancelled `source`: someone else has the selection now. What they
    /// offer is in the `selection` event that came before this, or that follows: compositors
    /// send it right after the cancel, and until then there is nothing right to announce.
    fn cancelled(&mut self, source: u64) -> Option<Announcement> {
        if self.own.as_ref()?.source != source {
            return None;
        }
        self.own = None;
        let seen = self.seen.clone()?;
        self.announce(seen, false)
    }

    /// The compositor reports the selection to be `mime_types` (`None` for nothing). Returns
    /// whether the offer it comes with is worth keeping to read from, and what to announce.
    fn selection(&mut self, mime_types: Option<Vec<String>>) -> (bool, Option<Announcement>) {
        let keep = mime_types.is_some();
        let mime_types = mime_types.unwrap_or_default();
        // The compositor handing a claim of the session back is not news, and nothing to
        // read; it can arrive after the session has moved on to another claim, or none.
        if let Some(echo) = self
            .echoes
            .iter()
            .position(|(_, claimed)| same_types(claimed, &mime_types))
        {
            self.echoes.remove(echo);
            return (false, None);
        }
        if self.own.is_some() {
            self.seen = Some(mime_types);
            return (keep, None);
        }
        self.seen = Some(mime_types.clone());
        (keep, self.announce(mime_types, false))
    }
}

// Transfers

/// Pastes of the session's selection that wait for it to say where the data comes from.
struct Transfers<T> {
    next: u32,
    waiting: HashMap<u32, (T, Instant)>,
}

impl<T> Transfers<T> {
    fn new() -> Self {
        Self {
            next: 1,
            waiting: HashMap::new(),
        }
    }

    /// Holds `value` until the session answers or [`ANSWER_TIMEOUT`] passes from `now`,
    /// and returns the serial the answer must carry. Serials do not repeat while in use.
    fn begin(&mut self, value: T, now: Instant) -> u32 {
        let serial = loop {
            let serial = self.next;
            self.next = self.next.wrapping_add(1);
            if !self.waiting.contains_key(&serial) {
                break serial;
            }
        };
        self.waiting.insert(serial, (value, now + ANSWER_TIMEOUT));
        serial
    }

    /// What waits under `serial`; a serial answers once.
    fn take(&mut self, serial: u32) -> Option<T> {
        self.waiting.remove(&serial).map(|(value, _)| value)
    }

    /// Drops what has waited too long at `now`, and returns the serials.
    fn expire(&mut self, now: Instant) -> Vec<u32> {
        let late: Vec<u32> = self
            .waiting
            .iter()
            .filter(|(_, (_, deadline))| *deadline <= now)
            .map(|(serial, _)| *serial)
            .collect();
        for serial in &late {
            self.waiting.remove(serial);
        }
        late
    }

    fn next_deadline(&self) -> Option<Instant> {
        self.waiting.values().map(|(_, deadline)| *deadline).min()
    }
}

// The public handle

/// What the thread is asked to do.
enum Command {
    SetSelection(Vec<String>),
    Write {
        serial: u32,
        reply: oneshot::Sender<Result<OwnedFd, Error>>,
    },
    WriteDone {
        serial: u32,
        success: bool,
    },
    Read {
        mime_type: String,
        reply: oneshot::Sender<Result<OwnedFd, Error>>,
    },
}

/// A connection to the compositor's clipboard. Dropping it gives up the selection the
/// session owned and ends the thread.
pub struct Clipboard {
    commands: Sender<Command>,
}

impl Clipboard {
    /// Connects, binds the seat's data device and waits for the current selection. Blocks,
    /// so run it off the bus executor. The events come out of the second value.
    pub fn connect() -> Result<(Self, events_channel::UnboundedReceiver<Event>), Error> {
        let (commands, channel) = channel::channel();
        let (events_tx, events_rx) = events_channel::unbounded();
        let (ready_tx, ready_rx) = mpsc::channel();
        std::thread::Builder::new()
            .name("clipboard".into())
            .spawn(move || run(channel, events_tx, ready_tx))
            .map_err(|e| error("cannot start the clipboard thread", e))?;
        match ready_rx.recv() {
            Ok(Ok(())) => Ok((Self { commands }, events_rx)),
            Ok(Err(e)) => Err(e),
            Err(_) => Err(Error("the clipboard thread ended while starting".into())),
        }
    }

    fn send(&self, command: Command) -> Result<(), Error> {
        self.commands
            .send(command)
            .map_err(|_| Error("the clipboard connection is gone".into()))
    }

    /// Makes the session the owner of the selection, offering `mime_types`; none gives
    /// the selection up (and leaves another client's alone).
    pub fn set_selection(&self, mime_types: Vec<String>) -> Result<(), Error> {
        self.send(Command::SetSelection(mime_types))
    }

    /// The write end of the paste `serial` asked for in [`Event::Transfer`], for the
    /// session to fill. A serial answers once.
    pub async fn selection_write(&self, serial: u32) -> Result<OwnedFd, Error> {
        let (reply, answer) = oneshot::channel();
        self.send(Command::Write { serial, reply })?;
        answer
            .await
            .map_err(|_| Error("the clipboard connection is gone".into()))?
    }

    /// The session is through with paste `serial`. Whatever has not been written is lost
    /// when it says it failed, and a paste it never wrote anything for is closed at once.
    pub fn selection_write_done(&self, serial: u32, success: bool) -> Result<(), Error> {
        self.send(Command::WriteDone { serial, success })
    }

    /// The read end of the selection as `mime_type`, or as the closest way the selection
    /// spells it ([`negotiate`]).
    pub async fn selection_read(&self, mime_type: String) -> Result<OwnedFd, Error> {
        let (reply, answer) = oneshot::channel();
        self.send(Command::Read { mime_type, reply })?;
        answer
            .await
            .map_err(|_| Error("the clipboard connection is gone".into()))?
    }
}

/// Whether the compositor has a data-control protocol to use.
pub fn available() -> bool {
    let probe = || -> Result<bool, Error> {
        let connection = Connection::connect_to_env().map_err(|e| error("cannot connect", e))?;
        let (globals, _queue) = registry_queue_init::<Wl>(&connection)
            .map_err(|e| error("cannot list the globals", e))?;
        let has = |interface: &str| {
            globals
                .contents()
                .with_list(|list| list.iter().any(|g| g.interface == interface))
        };
        Ok(has(WlSeat::interface().name)
            && (has(ExtDataControlManagerV1::interface().name)
                || has(ZwlrDataControlManagerV1::interface().name)))
    };
    probe().unwrap_or_else(|e| {
        log::warn!("cannot ask the compositor for the clipboard: {e}");
        false
    })
}

// The thread

/// The two data-control protocols are the same one under different names; these wrap the
/// pairs so the rest does not care which the compositor has.
#[derive(Clone)]
enum Offer {
    Ext(ExtDataControlOfferV1),
    Wlr(ZwlrDataControlOfferV1),
}

/// The types an offer announced, which arrive as events right after it is created.
#[derive(Default)]
struct Mimes(Mutex<Vec<String>>);

impl Mimes {
    fn push(&self, mime_type: String) {
        self.0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(mime_type);
    }

    fn list(&self) -> Vec<String> {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }
}

impl Offer {
    fn mimes(&self) -> Vec<String> {
        let mimes = match self {
            Offer::Ext(offer) => offer.data::<Mimes>(),
            Offer::Wlr(offer) => offer.data::<Mimes>(),
        };
        mimes.map(Mimes::list).unwrap_or_default()
    }

    fn receive(&self, mime_type: &str, fd: std::os::fd::BorrowedFd<'_>) {
        match self {
            Offer::Ext(offer) => offer.receive(mime_type.to_owned(), fd),
            Offer::Wlr(offer) => offer.receive(mime_type.to_owned(), fd),
        }
    }

    fn destroy(&self) {
        match self {
            Offer::Ext(offer) => offer.destroy(),
            Offer::Wlr(offer) => offer.destroy(),
        }
    }
}

/// What the session offers the selection through, with the device it is published on.
enum Source {
    Ext(ExtDataControlSourceV1, ExtDataControlDeviceV1),
    Wlr(ZwlrDataControlSourceV1, ZwlrDataControlDeviceV1),
}

impl Source {
    fn offer(&self, mime_type: &str) {
        match self {
            Source::Ext(source, _) => source.offer(mime_type.to_owned()),
            Source::Wlr(source, _) => source.offer(mime_type.to_owned()),
        }
    }

    fn publish(&self) {
        match self {
            Source::Ext(source, device) => device.set_selection(Some(source)),
            Source::Wlr(source, device) => device.set_selection(Some(source)),
        }
    }

    fn destroy(&self) {
        match self {
            Source::Ext(source, _) => source.destroy(),
            Source::Wlr(source, _) => source.destroy(),
        }
    }
}

/// The manager and the data device of whichever protocol the compositor has.
enum Backend {
    Ext {
        manager: ExtDataControlManagerV1,
        device: ExtDataControlDeviceV1,
    },
    Wlr {
        manager: ZwlrDataControlManagerV1,
        device: ZwlrDataControlDeviceV1,
    },
}

impl Backend {
    /// Prefers `ext_data_control_v1`, the one that is standardised.
    fn bind(globals: &GlobalList, qh: &QueueHandle<Wl>, seat: &WlSeat) -> Result<Self, Error> {
        if let Ok(manager) = globals.bind::<ExtDataControlManagerV1, _, _>(qh, 1..=1, ()) {
            let device = manager.get_data_device(seat, qh, ());
            return Ok(Backend::Ext { manager, device });
        }
        if let Ok(manager) = globals.bind::<ZwlrDataControlManagerV1, _, _>(qh, 1..=1, ()) {
            let device = manager.get_data_device(seat, qh, ());
            return Ok(Backend::Wlr { manager, device });
        }
        Err(Error(
            "the compositor has neither ext_data_control_manager_v1 nor zwlr_data_control_manager_v1"
                .into(),
        ))
    }

    fn create_source(&self, qh: &QueueHandle<Wl>, id: u64) -> Source {
        match self {
            Backend::Ext { manager, device } => {
                Source::Ext(manager.create_data_source(qh, id), device.clone())
            }
            Backend::Wlr { manager, device } => {
                Source::Wlr(manager.create_data_source(qh, id), device.clone())
            }
        }
    }

    fn unset(&self) {
        match self {
            Backend::Ext { device, .. } => device.set_selection(None),
            Backend::Wlr { device, .. } => device.set_selection(None),
        }
    }

    fn destroy(&self) {
        match self {
            Backend::Ext { manager, device } => {
                device.destroy();
                manager.destroy();
            }
            Backend::Wlr { manager, device } => {
                device.destroy();
                manager.destroy();
            }
        }
    }
}

/// The thread's state.
struct Wl {
    qh: QueueHandle<Wl>,
    display: WlDisplay,
    backend: Backend,
    events: events_channel::UnboundedSender<Event>,
    tracker: Tracker,
    /// The source of the selection the session owns.
    source: Option<Source>,
    next_source: u64,
    /// What the compositor says the selection is, to read from.
    offer: Option<Offer>,
    /// The write ends the compositor gave for pastes of the session's selection.
    transfers: Transfers<OwnedFd>,
    /// Set while connecting: what the selection is at the start is not news.
    quiet: bool,
    done: bool,
}

impl Wl {
    fn emit(&self, announcement: Option<Announcement>) {
        if let Some(announcement) = announcement
            && !self.quiet
        {
            // The session is gone when the receiver is; the thread ends with it.
            let _ = self
                .events
                .unbounded_send(Event::OwnerChanged(announcement));
        }
    }

    fn apply(&mut self, command: Command) {
        match command {
            Command::SetSelection(mime_types) => self.set_selection(unique(mime_types)),
            Command::Write { serial, reply } => {
                let fd = self
                    .transfers
                    .take(serial)
                    .ok_or_else(|| Error(format!("no paste is waiting for serial {serial}")));
                let _ = reply.send(fd);
            }
            Command::WriteDone { serial, success } => {
                // A paste the session answered is not here any more; one it refused to is,
                // and closing the fd is what lets the pasting client stop waiting.
                if self.transfers.take(serial).is_some() {
                    log::debug!("paste {serial} ended without data (success: {success})");
                } else if !success {
                    log::debug!("the session failed to write paste {serial}");
                }
            }
            Command::Read { mime_type, reply } => {
                let _ = reply.send(self.read(&mime_type));
            }
        }
    }

    fn set_selection(&mut self, mime_types: Vec<String>) {
        if mime_types.is_empty() {
            // Not the session's selection to give up.
            if let Some(source) = self.source.take() {
                self.backend.unset();
                source.destroy();
                self.drop_offer();
                let announcement = self.tracker.release();
                self.emit(announcement);
            }
            return;
        }
        self.next_source += 1;
        let id = self.next_source;
        let source = self.backend.create_source(&self.qh, id);
        for mime_type in &mime_types {
            source.offer(mime_type);
        }
        source.publish();
        // The compositor's answer to this marks the end of the claim's possible echoes.
        self.display.sync(&self.qh, id);
        if let Some(old) = self.source.replace(source) {
            old.destroy();
        }
        self.drop_offer();
        let announcement = self.tracker.claim(id, mime_types);
        self.emit(announcement);
    }

    fn drop_offer(&mut self) {
        if let Some(offer) = self.offer.take() {
            offer.destroy();
        }
    }

    fn read(&mut self, mime_type: &str) -> Result<OwnedFd, Error> {
        if self.tracker.owns() {
            return Err(Error("the session owns the selection".into()));
        }
        let offer = self
            .offer
            .as_ref()
            .ok_or_else(|| Error("nothing is selected".into()))?;
        let offered = offer.mimes();
        let chosen = negotiate(&offered, mime_type)
            .ok_or_else(|| Error(format!("the selection is not offered as {mime_type}")))?;
        let (reader, writer) = io::pipe().map_err(|e| error("cannot make a pipe", e))?;
        offer.receive(chosen, writer.as_fd());
        Ok(OwnedFd::from(reader))
    }

    /// The compositor reports a new selection.
    fn selection(&mut self, offer: Option<Offer>) {
        let mime_types = offer.as_ref().map(Offer::mimes);
        let (keep, announcement) = self.tracker.selection(mime_types);
        self.drop_offer();
        match offer {
            Some(offer) if keep => self.offer = Some(offer),
            Some(offer) => offer.destroy(),
            None => {}
        }
        self.emit(announcement);
    }

    /// The compositor asks the session's source for its data.
    fn send_requested(&mut self, source: u64, mime_type: String, fd: OwnedFd) {
        if !self.tracker.serves(source, &mime_type) {
            // Dropping the fd tells the pasting client there is nothing.
            return;
        }
        let serial = self.transfers.begin(fd, Instant::now());
        let _ = self
            .events
            .unbounded_send(Event::Transfer { mime_type, serial });
    }

    fn cancelled(&mut self, source: u64) {
        let announcement = self.tracker.cancelled(source);
        // The session's current source is the one that was cancelled, and is no use any more;
        // a cancel of a source it replaced does not concern the current one.
        if !self.tracker.owns()
            && let Some(source) = self.source.take()
        {
            source.destroy();
        }
        self.emit(announcement);
    }

    fn shutdown(&mut self) {
        if self.done {
            return;
        }
        self.done = true;
        if let Some(source) = self.source.take() {
            self.backend.unset();
            source.destroy();
        }
        self.drop_offer();
        self.backend.destroy();
    }
}

fn run(
    commands: Channel<Command>,
    events: events_channel::UnboundedSender<Event>,
    ready: mpsc::Sender<Result<(), Error>>,
) {
    let mut event_loop = match EventLoop::<Wl>::try_new() {
        Ok(event_loop) => event_loop,
        Err(e) => {
            let _ = ready.send(Err(error("cannot start the event loop", e)));
            return;
        }
    };
    let (mut wl, queue, connection) = match connect(events) {
        Ok(connected) => connected,
        Err(e) => {
            let _ = ready.send(Err(e));
            return;
        }
    };
    let handle = event_loop.handle();
    let inserted = WaylandSource::new(connection.clone(), queue)
        .insert(handle.clone())
        .map(|_| ())
        .map_err(|e| error("cannot watch the Wayland connection", e))
        .and_then(|()| {
            handle
                .insert_source(commands, |event, _, wl| match event {
                    ChannelEvent::Msg(command) => wl.apply(command),
                    ChannelEvent::Closed => wl.shutdown(),
                })
                .map(|_| ())
                .map_err(|e| error("cannot watch the command channel", e))
        });
    if let Err(e) = inserted {
        let _ = ready.send(Err(e));
        return;
    }
    let _ = ready.send(Ok(()));

    while !wl.done {
        let timeout = wl
            .transfers
            .next_deadline()
            .map(|deadline| deadline.saturating_duration_since(Instant::now()));
        if let Err(e) = event_loop.dispatch(timeout, &mut wl) {
            log::warn!("the clipboard thread's event loop failed: {e}");
            break;
        }
        for serial in wl.transfers.expire(Instant::now()) {
            log::debug!("the session did not answer paste {serial} in time");
        }
    }
    wl.shutdown();
    if let Err(e) = connection.flush() {
        log::debug!("cannot flush the last clipboard requests: {e}");
    }
}

/// Connects, binds the data device and waits for the selection that is there at the start.
fn connect(
    events: events_channel::UnboundedSender<Event>,
) -> Result<(Wl, EventQueue<Wl>, Connection), Error> {
    let connection = Connection::connect_to_env().map_err(|e| error("cannot connect", e))?;
    let (globals, mut queue) =
        registry_queue_init::<Wl>(&connection).map_err(|e| error("cannot list the globals", e))?;
    let qh = queue.handle();
    let seat: WlSeat = globals
        .bind(&qh, 1..=1, ())
        .map_err(|e| error("no wl_seat", e))?;
    let backend = Backend::bind(&globals, &qh, &seat)?;
    let mut wl = Wl {
        qh,
        display: connection.display(),
        backend,
        events,
        tracker: Tracker::default(),
        source: None,
        next_source: 0,
        offer: None,
        transfers: Transfers::new(),
        quiet: true,
        done: false,
    };
    // The first `selection` event comes as the device is bound.
    queue
        .roundtrip(&mut wl)
        .map_err(|e| error("the compositor stopped answering", e))?;
    wl.quiet = false;
    Ok((wl, queue, connection))
}

impl Dispatch<WlRegistry, GlobalListContents> for Wl {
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

delegate_noop!(Wl: ignore WlSeat);

impl Dispatch<WlCallback, u64> for Wl {
    fn event(
        wl: &mut Self,
        _: &WlCallback,
        event: wl_callback::Event,
        claim: &u64,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_callback::Event::Done { .. } = event {
            wl.tracker.settled(*claim);
        }
    }
}

/// Everything the protocol's four objects do is the same in both families; this is the
/// handling of each, written once.
macro_rules! protocol {
    (
        $variant:ident, $manager:ty,
        $device:ty, $device_events:ident,
        $source:ty, $source_events:ident,
        $offer:ty, $offer_events:ident
    ) => {
        delegate_noop!(Wl: ignore $manager);

        impl Dispatch<$offer, Mimes> for Wl {
            fn event(
                _: &mut Self,
                _: &$offer,
                event: $offer_events::Event,
                mimes: &Mimes,
                _: &Connection,
                _: &QueueHandle<Self>,
            ) {
                if let $offer_events::Event::Offer { mime_type } = event {
                    mimes.push(mime_type);
                }
            }
        }

        impl Dispatch<$source, u64> for Wl {
            fn event(
                wl: &mut Self,
                _: &$source,
                event: $source_events::Event,
                source: &u64,
                _: &Connection,
                _: &QueueHandle<Self>,
            ) {
                match event {
                    $source_events::Event::Send { mime_type, fd } => {
                        wl.send_requested(*source, mime_type, fd)
                    }
                    $source_events::Event::Cancelled => wl.cancelled(*source),
                    _ => {}
                }
            }
        }

        impl Dispatch<$device, ()> for Wl {
            fn event(
                wl: &mut Self,
                _: &$device,
                event: $device_events::Event,
                _: &(),
                _: &Connection,
                _: &QueueHandle<Self>,
            ) {
                match event {
                    $device_events::Event::Selection { id } => {
                        wl.selection(id.map(Offer::$variant))
                    }
                    // The primary selection is not the clipboard; its offers still have to
                    // be destroyed.
                    $device_events::Event::PrimarySelection { id: Some(offer) } => offer.destroy(),
                    $device_events::Event::Finished => {
                        log::warn!("the compositor ended the clipboard device");
                        wl.shutdown();
                    }
                    _ => {}
                }
            }

            event_created_child!(Wl, $device, [
                $device_events::EVT_DATA_OFFER_OPCODE => ($offer, Mimes::default())
            ]);
        }
    };
}

protocol!(
    Ext,
    ExtDataControlManagerV1,
    ExtDataControlDeviceV1,
    ext_data_control_device_v1,
    ExtDataControlSourceV1,
    ext_data_control_source_v1,
    ExtDataControlOfferV1,
    ext_data_control_offer_v1
);
protocol!(
    Wlr,
    ZwlrDataControlManagerV1,
    ZwlrDataControlDeviceV1,
    zwlr_data_control_device_v1,
    ZwlrDataControlSourceV1,
    zwlr_data_control_source_v1,
    ZwlrDataControlOfferV1,
    zwlr_data_control_offer_v1
);

#[cfg(test)]
mod tests {
    use super::*;

    fn types(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    fn announced(list: &[&str], owner: bool) -> Option<Announcement> {
        Some(Announcement {
            mime_types: types(list),
            session_is_owner: owner,
        })
    }

    #[test]
    fn offered_types_lose_blanks_and_repeats_but_keep_their_order() {
        assert_eq!(
            unique(types(&["text/html", "", "text/plain", "text/html"])),
            types(&["text/html", "text/plain"])
        );
    }

    #[test]
    fn a_type_is_read_as_itself_when_offered() {
        let offered = types(&["image/png", "text/plain"]);
        assert_eq!(negotiate(&offered, "image/png"), Some("image/png"));
        assert_eq!(negotiate(&offered, "text/plain"), Some("text/plain"));
    }

    #[test]
    fn case_and_blanks_do_not_make_another_type() {
        let offered = types(&["text/plain; charset=UTF-8"]);
        assert_eq!(
            negotiate(&offered, "text/plain;charset=utf-8"),
            Some("text/plain; charset=UTF-8")
        );
    }

    #[test]
    fn utf8_text_is_read_whichever_way_the_selection_spells_it() {
        let x11 = types(&["TARGETS", "UTF8_STRING"]);
        assert_eq!(
            negotiate(&x11, "text/plain;charset=utf-8"),
            Some("UTF8_STRING")
        );
        let plain = types(&["text/plain"]);
        assert_eq!(negotiate(&plain, "UTF8_STRING"), Some("text/plain"));
    }

    #[test]
    fn the_best_spelling_of_text_wins() {
        let offered = types(&["text/plain", "UTF8_STRING", "text/plain;charset=utf-8"]);
        assert_eq!(
            negotiate(&offered, "text/plain;charset=utf8"),
            Some("text/plain;charset=utf-8")
        );
        assert_eq!(
            negotiate(
                &types(&["text/plain", "UTF8_STRING"]),
                "text/plain;charset=utf-8"
            ),
            Some("UTF8_STRING")
        );
    }

    #[test]
    fn latin1_text_is_not_passed_off_as_utf8() {
        let offered = types(&["STRING", "COMPOUND_TEXT"]);
        assert_eq!(negotiate(&offered, "text/plain;charset=utf-8"), None);
        assert_eq!(negotiate(&offered, "UTF8_STRING"), None);
    }

    #[test]
    fn other_types_have_no_stand_ins() {
        let offered = types(&["text/html"]);
        assert_eq!(negotiate(&offered, "text/plain"), None);
        assert_eq!(negotiate(&offered, "image/png"), None);
        assert_eq!(negotiate(&[], "text/plain"), None);
    }

    #[test]
    fn serials_start_at_one_and_never_repeat_while_waiting() {
        let now = Instant::now();
        let mut transfers = Transfers::new();
        assert_eq!(transfers.begin('a', now), 1);
        assert_eq!(transfers.begin('b', now), 2);
        assert_eq!(transfers.take(1), Some('a'));
        assert_eq!(transfers.begin('c', now), 3);
    }

    #[test]
    fn a_serial_answers_once() {
        let mut transfers = Transfers::new();
        let serial = transfers.begin("fd", Instant::now());
        assert_eq!(transfers.take(serial), Some("fd"));
        assert_eq!(transfers.take(serial), None);
        assert_eq!(transfers.take(99), None);
    }

    #[test]
    fn a_wrapped_counter_skips_serials_still_waiting() {
        let now = Instant::now();
        let mut transfers = Transfers::new();
        transfers.next = u32::MAX;
        assert_eq!(transfers.begin('a', now), u32::MAX);
        transfers.waiting.insert(0, ('z', now + ANSWER_TIMEOUT));
        // 0 is taken, so the next free one after the wrap is 1.
        assert_eq!(transfers.begin('b', now), 1);
    }

    #[test]
    fn unanswered_pastes_expire_and_answered_ones_do_not() {
        let start = Instant::now();
        let mut transfers = Transfers::new();
        let slow = transfers.begin("slow", start);
        let answered = transfers.begin("answered", start);
        let late = transfers.begin("late", start + Duration::from_secs(10));
        assert_eq!(transfers.take(answered), Some("answered"));

        assert_eq!(transfers.next_deadline(), Some(start + ANSWER_TIMEOUT));
        assert!(transfers.expire(start + Duration::from_secs(14)).is_empty());
        assert_eq!(transfers.expire(start + ANSWER_TIMEOUT), vec![slow]);
        assert_eq!(
            transfers.next_deadline(),
            Some(start + Duration::from_secs(10) + ANSWER_TIMEOUT)
        );
        assert_eq!(transfers.take(late), Some("late"));
        assert_eq!(transfers.next_deadline(), None);
    }

    #[test]
    fn the_selection_of_others_is_announced_once_per_change() {
        let mut tracker = Tracker::default();
        assert_eq!(
            tracker.selection(Some(types(&["text/plain"]))),
            (true, announced(&["text/plain"], false))
        );
        assert_eq!(
            tracker.selection(Some(types(&["text/plain"]))),
            (true, None)
        );
        assert_eq!(tracker.selection(None), (false, announced(&[], false)));
    }

    #[test]
    fn claiming_announces_ownership_and_serves_only_what_was_offered() {
        let mut tracker = Tracker::default();
        assert_eq!(
            tracker.claim(1, types(&["text/plain", "image/png"])),
            announced(&["text/plain", "image/png"], true)
        );
        assert!(tracker.owns());
        assert!(tracker.serves(1, "image/png"));
        assert!(!tracker.serves(1, "text/html"));
        assert!(!tracker.serves(2, "image/png"));
    }

    #[test]
    fn the_compositor_echoing_the_claim_changes_nothing() {
        let mut tracker = Tracker::default();
        tracker.claim(1, types(&["text/plain", "image/png"]));
        // Same types, in another order: still the session's own.
        assert_eq!(
            tracker.selection(Some(types(&["image/png", "text/plain"]))),
            (false, None)
        );
        assert!(tracker.owns());
        // An echo comes once: the same types again are someone else's offer.
        assert_eq!(
            tracker.selection(Some(types(&["image/png", "text/plain"]))),
            (true, None)
        );
    }

    #[test]
    fn an_echo_after_the_session_moved_on_is_still_an_echo() {
        let mut tracker = Tracker::default();
        tracker.claim(1, types(&["text/plain"]));
        tracker.claim(2, types(&["image/png"]));
        assert_eq!(
            tracker.selection(Some(types(&["text/plain"]))),
            (false, None)
        );
        assert_eq!(
            tracker.selection(Some(types(&["image/png"]))),
            (false, None)
        );

        tracker.release();
        tracker.claim(3, types(&["text/html"]));
        tracker.release();
        assert_eq!(
            tracker.selection(Some(types(&["text/html"]))),
            (false, None)
        );
        // What the compositor says once it has the release.
        assert_eq!(tracker.selection(None), (false, None));
    }

    #[test]
    fn a_selection_after_the_compositor_caught_up_is_not_an_echo() {
        let mut tracker = Tracker::default();
        tracker.claim(1, types(&["text/plain"]));
        tracker.release();
        tracker.settled(1);
        assert_eq!(
            tracker.selection(Some(types(&["text/plain"]))),
            (true, announced(&["text/plain"], false))
        );
    }

    #[test]
    fn a_selection_seen_while_owning_waits_for_the_cancel() {
        let mut tracker = Tracker::default();
        tracker.claim(1, types(&["text/plain"]));
        // Another client's selection, before the compositor cancels the source.
        assert_eq!(tracker.selection(Some(types(&["image/png"]))), (true, None));
        assert!(tracker.owns());
        assert_eq!(tracker.cancelled(1), announced(&["image/png"], false));
        assert!(!tracker.owns());
    }

    #[test]
    fn a_cancel_before_any_selection_is_seen_waits_for_the_next_one() {
        let mut tracker = Tracker::default();
        tracker.claim(1, types(&["text/plain"]));
        // Nothing seen since the claim yet: wait for it rather than announce a guess.
        assert_eq!(tracker.cancelled(1), None);
        assert_eq!(
            tracker.selection(Some(types(&["image/png"]))),
            (true, announced(&["image/png"], false))
        );
    }

    #[test]
    fn the_cancel_of_a_replaced_source_is_not_the_loss_of_the_selection() {
        let mut tracker = Tracker::default();
        tracker.claim(1, types(&["text/plain"]));
        tracker.claim(2, types(&["image/png"]));
        assert_eq!(tracker.cancelled(1), None);
        assert!(tracker.owns());
        assert!(tracker.serves(2, "image/png"));
        assert!(!tracker.serves(1, "text/plain"));
    }

    #[test]
    fn giving_the_selection_up_announces_an_empty_one() {
        let mut tracker = Tracker::default();
        tracker.claim(1, types(&["text/plain"]));
        assert_eq!(tracker.release(), announced(&[], false));
        assert!(!tracker.owns());
        assert_eq!(tracker.cancelled(1), None);
    }
}
