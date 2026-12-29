//! An EIS server in receiver context for one input capture session: the file descriptor
//! `InputCapture.ConnectToEIS` hands to the app is one end of a socket pair, the app's libei
//! (a receiver context) connects to it, and this thread sends the captured input to the app
//! while a capture lasts. It is the mirror of [`crate::eis`], which takes what a sender sends.
//!
//! # What the client sees
//!
//! One seat that offers what the user granted: a pointer (with buttons and scrolling) and a
//! keyboard carrying the compositor's keymap. The devices are made when the client binds the
//! capabilities and are resumed at once; a client that binds only buttons or scrolling gets a
//! device of that. There is no touch and no absolute pointer: captured pointer input is
//! relative.
//!
//! # A capture
//!
//! [`Feed::start`] begins one: every device gets `start_emulating` with the activation id as
//! its sequence, which is how the app ties the events to the portal's `Activated` signal.
//! Each [`Input`] then goes out as the event of the device that has the capability, followed
//! by a `frame`. [`Feed::stop`] ends it: whatever the app still holds down (a key, a button)
//! is released first, so nothing stays stuck on the other machine, then the devices get
//! `stop_emulating`. Input outside a capture is dropped, and so is the release of a key or
//! button that went down before the capture began: the app never saw it go down.
//!
//! # Following the session
//!
//! The thread ends, and so disconnects the client, when the [`Server`] is dropped, which is
//! what closing the session does. A client that goes first is reported to whoever started
//! the server, which ends the capture under way. When the compositor changes the keymap the keyboard is
//! made again with the new one, as libei clients expect.

use std::{
    collections::BTreeSet,
    io,
    os::{fd::OwnedFd, unix::net::UnixStream},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread::JoinHandle,
};

use calloop::{
    EventLoop, LoopSignal, PostAction,
    channel::{self, Channel, Event as ChannelEvent, Sender},
};
use reis::{
    calloop::{EisRequestSource, EisRequestSourceEvent},
    eis::{
        self, button::ButtonState, connection::DisconnectReason, device::DeviceType,
        handshake::ContextType, keyboard::KeyState, keyboard::KeymapType,
    },
    enumflags2::{BitFlags, make_bitflags},
    request::{Connection, Device, DeviceCapability, EisRequest, Seat},
};

use crate::virtual_input::Keymap;

type Capabilities = BitFlags<DeviceCapability>;

const POINTER: Capabilities = make_bitflags!(DeviceCapability::{Pointer | Button | Scroll});
const KEYBOARD: Capabilities = make_bitflags!(DeviceCapability::{Keyboard});

/// One event of captured input, in libei's terms.
#[derive(Clone, Debug, PartialEq)]
pub enum Input {
    /// Relative pointer motion in logical pixels.
    Motion {
        dx: f64,
        dy: f64,
    },
    /// An evdev button code.
    Button {
        code: u32,
        pressed: bool,
    },
    /// Smooth scrolling in pixels.
    Scroll {
        dx: f64,
        dy: f64,
    },
    /// Wheel movement in `v120` units (120 is one click).
    ScrollDiscrete {
        dx: i32,
        dy: i32,
    },
    ScrollStop {
        x: bool,
        y: bool,
    },
    /// An evdev key code.
    Key {
        code: u32,
        pressed: bool,
    },
    /// The modifier and layout state, as `wl_keyboard.modifiers` reports it.
    Modifiers {
        depressed: u32,
        latched: u32,
        locked: u32,
        group: u32,
    },
}

/// What the server thread is told.
enum Message {
    Keymap(Arc<Keymap>),
    Start(u32),
    Input(Input),
    Stop,
    Quit,
}

/// How the capturing side talks to the server. Cheap to clone; sends never block, and are
/// dropped once the server is gone.
#[derive(Clone)]
pub struct Feed(Sender<Message>, Arc<AtomicBool>);

impl Feed {
    /// Whether the server still has a client to feed: false once the client has gone.
    pub fn alive(&self) -> bool {
        self.1.load(Ordering::Acquire)
    }

    /// The compositor's keymap, when it is not the one the server was started with.
    pub fn keymap(&self, keymap: Arc<Keymap>) {
        let _ = self.0.send(Message::Keymap(keymap));
    }

    /// A capture begins; `activation` is the portal's activation id.
    pub fn start(&self, activation: u32) {
        let _ = self.0.send(Message::Start(activation));
    }

    pub fn input(&self, input: Input) {
        let _ = self.0.send(Message::Input(input));
    }

    /// The capture ends.
    pub fn stop(&self) {
        let _ = self.0.send(Message::Stop);
    }
}

/// What the session may capture.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Config {
    pub keyboard: bool,
    pub pointer: bool,
}

impl Config {
    /// What the seat offers: all that was granted. A keyboard device itself waits for the
    /// compositor's keymap, which it carries.
    fn capabilities(self) -> Capabilities {
        let mut offered = Capabilities::empty();
        if self.pointer {
            offered |= POINTER;
        }
        if self.keyboard {
            offered |= KEYBOARD;
        }
        offered
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Pointer,
    Keyboard,
}

impl Kind {
    const ALL: [Kind; 2] = [Kind::Pointer, Kind::Keyboard];

    fn name(self) -> &'static str {
        match self {
            Kind::Pointer => "pointer",
            Kind::Keyboard => "keyboard",
        }
    }

    /// The capabilities this device has when the client has bound `bound`; none when the
    /// client wants no such device.
    fn wanted(self, bound: Capabilities) -> Capabilities {
        match self {
            Kind::Pointer => bound & POINTER,
            Kind::Keyboard => bound & KEYBOARD,
        }
    }
}

/// A device that has been announced.
struct Live {
    kind: Kind,
    caps: Capabilities,
    device: Device,
}

/// The connected client.
struct Client {
    connection: Connection,
    seat: Seat,
    /// Every capability bound so far.
    bound: Capabilities,
    devices: Vec<Live>,
}

impl Client {
    fn device(&self, capability: DeviceCapability) -> Option<&Device> {
        self.devices
            .iter()
            .map(|live| &live.device)
            .find(|d| d.has_capability(capability))
    }

    fn remove(&mut self, kind: Kind) {
        if let Some(at) = self.devices.iter().position(|live| live.kind == kind) {
            self.devices.remove(at).device.remove();
        }
    }
}

/// Microseconds on the monotonic clock, what libei timestamps are.
fn now_us() -> u64 {
    let mut now = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: `now` is a valid timespec and CLOCK_MONOTONIC always exists.
    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut now) };
    now.tv_sec as u64 * 1_000_000 + now.tv_nsec as u64 / 1_000
}

/// Everything the thread works on.
struct Thread {
    config: Config,
    keymap: Option<Arc<Keymap>>,
    client: Option<Client>,
    /// The activation id of the capture under way.
    sequence: Option<u32>,
    held_keys: BTreeSet<u32>,
    held_buttons: BTreeSet<u32>,
    stop: LoopSignal,
    /// Cleared when the client is gone, for the [`Feed`]s.
    alive: Arc<AtomicBool>,
    /// Called if the client goes of its own accord.
    lost: Option<Box<dyn FnOnce() + Send>>,
}

impl Thread {
    fn event(
        &mut self,
        event: Result<EisRequestSourceEvent, reis::Error>,
        connection: &Connection,
    ) -> PostAction {
        match event {
            Ok(EisRequestSourceEvent::Connected) => self.connected(connection),
            Ok(EisRequestSourceEvent::Request(request)) => self.request(request),
            Err(e) => {
                log::debug!("the EI client failed: {e}");
                self.finish()
            }
        }
    }

    fn connected(&mut self, connection: &Connection) -> PostAction {
        if connection.context_type() != ContextType::Receiver {
            connection.disconnected(
                DisconnectReason::Mode,
                Some("this server only takes receiver contexts"),
            );
            return self.finish();
        }
        let seat = connection.add_seat(Some("seat0"), self.config.capabilities());
        self.client = Some(Client {
            connection: connection.clone(),
            seat,
            bound: Capabilities::empty(),
            devices: Vec::new(),
        });
        // The handshake's last message is still buffered.
        self.flush();
        PostAction::Continue
    }

    fn request(&mut self, request: EisRequest) -> PostAction {
        let Some(client) = self.client.as_mut() else {
            return PostAction::Continue;
        };
        match request {
            EisRequest::Disconnect => return self.finish(),
            EisRequest::Bind(bind) => {
                client.bound |= bind.capabilities;
                self.sync_devices();
            }
            EisRequest::DeviceClosed(closed) => {
                if let Some(live) = client.devices.iter().find(|l| l.device == closed.device) {
                    let kind = live.kind;
                    client.remove(kind);
                }
            }
            // A receiver has nothing else to say.
            _ => {}
        }
        self.flush();
        PostAction::Continue
    }

    /// Makes the devices the client's bound capabilities call for, and replaces those whose
    /// capabilities changed. A device made during a capture joins it.
    fn sync_devices(&mut self) {
        let Some(client) = self.client.as_mut() else {
            return;
        };
        for kind in Kind::ALL {
            let mut wanted = kind.wanted(client.bound);
            if kind == Kind::Keyboard && self.keymap.is_none() {
                // A keyboard without the keymap to read its keys by is of no use to the
                // app: it comes when the keymap does.
                wanted = Capabilities::empty();
            }
            match client.devices.iter().find(|live| live.kind == kind) {
                Some(live) if live.caps == wanted => continue,
                Some(_) => client.remove(kind),
                None => {}
            }
            if wanted.is_empty() {
                continue;
            }
            let device = add_device(client, self.keymap.as_deref(), kind, wanted);
            if let Some(sequence) = self.sequence {
                device.start_emulating(sequence);
            }
            client.devices.push(Live {
                kind,
                caps: wanted,
                device,
            });
        }
    }

    fn keymap_changed(&mut self, keymap: Arc<Keymap>) {
        if self
            .keymap
            .as_ref()
            .is_some_and(|k| Arc::ptr_eq(k, &keymap))
        {
            return;
        }
        self.keymap = Some(keymap);
        if let Some(client) = self.client.as_mut() {
            client.remove(Kind::Keyboard);
            self.sync_devices();
            self.flush();
        }
    }

    fn start(&mut self, sequence: u32) {
        if self.sequence.is_some() {
            // The previous capture was never stopped; end it properly first.
            self.end();
        }
        self.sequence = Some(sequence);
        if let Some(client) = &self.client {
            for live in &client.devices {
                live.device.start_emulating(sequence);
            }
        }
        self.flush();
    }

    /// Ends the capture: lifts what the app holds, then stops the devices.
    fn end(&mut self) {
        if self.sequence.take().is_none() {
            return;
        }
        let keys = std::mem::take(&mut self.held_keys);
        let buttons = std::mem::take(&mut self.held_buttons);
        if let Some(client) = &self.client {
            for code in keys {
                send_key(client, code, false);
            }
            for code in buttons {
                send_button(client, code, false);
            }
            for live in &client.devices {
                live.device.stop_emulating();
            }
        }
    }

    fn input(&mut self, input: Input) {
        if self.sequence.is_none() {
            return;
        }
        let Some(client) = &self.client else {
            return;
        };
        match input {
            Input::Motion { dx, dy } => {
                if let Some(device) = client.device(DeviceCapability::Pointer)
                    && let Some(pointer) = device.interface::<eis::Pointer>()
                {
                    pointer.motion_relative(dx as f32, dy as f32);
                    device.frame(now_us());
                }
            }
            Input::Button { code, pressed } => {
                // A release of a button that went down before the capture is not the app's.
                let known = if pressed {
                    self.held_buttons.insert(code)
                } else {
                    self.held_buttons.remove(&code)
                };
                if known {
                    send_button(client, code, pressed);
                }
            }
            Input::Scroll { dx, dy } => {
                if let Some(device) = client.device(DeviceCapability::Scroll)
                    && let Some(scroll) = device.interface::<eis::Scroll>()
                {
                    scroll.scroll(dx as f32, dy as f32);
                    device.frame(now_us());
                }
            }
            Input::ScrollDiscrete { dx, dy } => {
                if let Some(device) = client.device(DeviceCapability::Scroll)
                    && let Some(scroll) = device.interface::<eis::Scroll>()
                {
                    scroll.scroll_discrete(dx, dy);
                    device.frame(now_us());
                }
            }
            Input::ScrollStop { x, y } => {
                if let Some(device) = client.device(DeviceCapability::Scroll)
                    && let Some(scroll) = device.interface::<eis::Scroll>()
                {
                    scroll.scroll_stop(x.into(), y.into(), 0);
                    device.frame(now_us());
                }
            }
            Input::Key { code, pressed } => {
                let known = if pressed {
                    self.held_keys.insert(code)
                } else {
                    self.held_keys.remove(&code)
                };
                if known {
                    send_key(client, code, pressed);
                }
            }
            Input::Modifiers {
                depressed,
                latched,
                locked,
                group,
            } => {
                // `ei_keyboard.modifiers` is version 2.
                if client.connection.interface_version("ei_keyboard") >= Some(2)
                    && let Some(device) = client.device(DeviceCapability::Keyboard)
                    && let Some(keyboard) = device.interface::<eis::Keyboard>()
                {
                    client.connection.with_next_serial(|serial| {
                        keyboard.modifiers(serial, depressed, locked, latched, group);
                    });
                    device.frame(now_us());
                }
            }
        }
    }

    fn flush(&self) {
        if let Some(client) = &self.client
            && let Err(e) = client.connection.flush()
        {
            log::debug!("cannot send to the EI client: {e}");
        }
    }

    /// The session is over: the client is told.
    fn quit(&mut self) {
        // Ending it from this side loses nothing.
        self.lost = None;
        self.end();
        if let Some(client) = &self.client {
            client
                .connection
                .disconnected(DisconnectReason::Disconnected, None);
        }
        self.flush();
        self.finish();
    }

    fn finish(&mut self) -> PostAction {
        self.client = None;
        self.alive.store(false, Ordering::Release);
        // After `alive` is cleared, which whoever is told looks at.
        if let Some(lost) = self.lost.take() {
            lost();
        }
        self.stop.stop();
        PostAction::Remove
    }
}

fn send_key(client: &Client, code: u32, pressed: bool) {
    if let Some(device) = client.device(DeviceCapability::Keyboard)
        && let Some(keyboard) = device.interface::<eis::Keyboard>()
    {
        keyboard.key(
            code,
            if pressed {
                KeyState::Press
            } else {
                KeyState::Released
            },
        );
        device.frame(now_us());
    }
}

fn send_button(client: &Client, code: u32, pressed: bool) {
    if let Some(device) = client.device(DeviceCapability::Button)
        && let Some(button) = device.interface::<eis::Button>()
    {
        button.button(
            code,
            if pressed {
                ButtonState::Press
            } else {
                ButtonState::Released
            },
        );
        device.frame(now_us());
    }
}

/// Announces a device of `kind` with `caps`, and resumes it.
fn add_device(client: &Client, keymap: Option<&Keymap>, kind: Kind, caps: Capabilities) -> Device {
    let device = client
        .seat
        .add_device(Some(kind.name()), DeviceType::Physical, caps, |device| {
            if caps.contains(DeviceCapability::Keyboard)
                && let Some(keymap) = keymap
                && let Some(keyboard) = device.interface::<eis::Keyboard>()
            {
                keyboard.keymap(KeymapType::Xkb, keymap.size(), keymap.fd());
            }
        });
    device.resumed();
    device
}

/// A running EIS server. Dropping it disconnects the client and waits for the thread.
pub struct Server {
    feed: Feed,
    thread: Option<JoinHandle<()>>,
}

impl Server {
    /// Starts serving one client. The returned descriptor is the client's end of the
    /// connection, to hand to the app. `lost` is called, on the server's thread, if the
    /// client disconnects or fails; not when the [`Server`] is dropped.
    pub fn start(
        config: Config,
        keymap: Option<Arc<Keymap>>,
        lost: impl FnOnce() + Send + 'static,
    ) -> io::Result<(Self, OwnedFd)> {
        let (server_end, client_end) = UnixStream::pair()?;
        let (messages, channel) = channel::channel();
        let (ready_tx, ready_rx) = mpsc::channel();
        let alive = Arc::new(AtomicBool::new(true));
        let thread = std::thread::Builder::new()
            .name("eis-capture".into())
            .spawn({
                let alive = alive.clone();
                let lost = Box::new(lost);
                move || serve(config, keymap, server_end, channel, &ready_tx, alive, lost)
            })?;
        match ready_rx.recv() {
            Ok(Ok(())) => Ok((
                Self {
                    feed: Feed(messages, alive),
                    thread: Some(thread),
                },
                client_end.into(),
            )),
            Ok(Err(e)) => Err(e),
            Err(_) => Err(io::Error::other("the EIS thread ended while starting")),
        }
    }

    pub fn feed(&self) -> Feed {
        self.feed.clone()
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        // Feeds held elsewhere keep the channel open, so the thread is told to end.
        let _ = self.feed.0.send(Message::Quit);
        if let Some(thread) = self.thread.take()
            && thread.join().is_err()
        {
            log::warn!("the EIS thread panicked");
        }
    }
}

fn serve(
    config: Config,
    keymap: Option<Arc<Keymap>>,
    socket: UnixStream,
    messages: Channel<Message>,
    ready: &mpsc::Sender<io::Result<()>>,
    alive: Arc<AtomicBool>,
    lost: Box<dyn FnOnce() + Send>,
) {
    let mut event_loop = match EventLoop::<Thread>::try_new() {
        Ok(event_loop) => event_loop,
        Err(e) => {
            let _ = ready.send(Err(io::Error::other(e)));
            return;
        }
    };
    let mut thread = Thread {
        config,
        keymap,
        client: None,
        sequence: None,
        held_keys: BTreeSet::new(),
        held_buttons: BTreeSet::new(),
        stop: event_loop.get_signal(),
        alive,
        lost: Some(lost),
    };
    let handle = event_loop.handle();
    let inserted = eis::Context::new(socket)
        .and_then(|context| {
            handle
                .insert_source(
                    EisRequestSource::new(context, 1),
                    |event, connection, thread: &mut Thread| Ok(thread.event(event, connection)),
                )
                .map_err(|e| io::Error::other(e.to_string()))
        })
        .and_then(|_| {
            handle
                .insert_source(messages, |event, _, thread| {
                    match event {
                        ChannelEvent::Msg(Message::Keymap(keymap)) => thread.keymap_changed(keymap),
                        ChannelEvent::Msg(Message::Start(sequence)) => thread.start(sequence),
                        ChannelEvent::Msg(Message::Input(input)) => thread.input(input),
                        ChannelEvent::Msg(Message::Stop) => thread.end(),
                        ChannelEvent::Msg(Message::Quit) | ChannelEvent::Closed => {
                            return thread.quit();
                        }
                    }
                    thread.flush();
                })
                .map_err(|e| io::Error::other(e.to_string()))
        });
    if let Err(e) = inserted {
        let _ = ready.send(Err(e));
        return;
    }
    let _ = ready.send(Ok(()));
    if let Err(e) = event_loop.run(None, &mut thread, |_| {}) {
        log::warn!("the EIS event loop failed: {e}");
    }
}

/// A libei client for tests, here and in the live tests of the capture engine.
#[cfg(test)]
pub(crate) mod testing {
    use std::{sync::mpsc, time::Duration};

    use reis::{
        ei,
        enumflags2::BitFlags,
        event::{DeviceCapability as Cap, EiEvent},
    };

    use super::*;

    /// How long a test waits for something that must happen.
    pub const WAIT: Duration = Duration::from_secs(10);

    /// A libei client: its events arrive on a thread of the test's.
    pub struct Client {
        pub context: ei::Context,
        pub events: mpsc::Receiver<EiEvent>,
    }

    impl Client {
        pub fn connect(fd: OwnedFd, context_type: ei::handshake::ContextType) -> Self {
            let (setup_tx, setup_rx) = mpsc::channel();
            let (tx, events) = mpsc::channel();
            // The events iterator cannot leave the thread that makes it.
            std::thread::spawn(move || {
                let context = ei::Context::new(UnixStream::from(fd)).expect("a socket");
                let (_, iterator) = context
                    .handshake_blocking("test client", context_type)
                    .expect("the handshake works");
                let _ = setup_tx.send(context);
                for event in iterator {
                    let Ok(event) = event else { break };
                    if tx.send(event).is_err() {
                        break;
                    }
                }
            });
            let context = setup_rx.recv_timeout(WAIT).expect("the handshake finishes");
            Self { context, events }
        }

        pub fn receiver(fd: OwnedFd) -> Self {
            Self::connect(fd, ei::handshake::ContextType::Receiver)
        }

        pub fn next(&self) -> EiEvent {
            self.events
                .recv_timeout(WAIT)
                .expect("the server sends an event")
        }

        /// The next event that is not a frame boundary.
        pub fn next_input(&self) -> EiEvent {
            loop {
                match self.next() {
                    EiEvent::Frame(_) => {}
                    other => return other,
                }
            }
        }

        /// Binds `caps` on the seat, and collects the devices that come with it until
        /// `count` of them are resumed. Returns the seat's capabilities as offered too.
        pub fn bind(&self, caps: BitFlags<Cap>, count: usize) -> Vec<reis::event::Device> {
            let EiEvent::SeatAdded(seat) = self.next() else {
                panic!("the first event is the seat");
            };
            assert_eq!(seat.seat.name(), Some("seat0"));
            seat.seat.bind_capabilities(caps);
            self.context.flush().expect("flushed");
            let mut devices = Vec::new();
            let mut resumed = 0;
            while resumed < count {
                match self.next() {
                    EiEvent::DeviceAdded(added) => devices.push(added.device),
                    EiEvent::DeviceResumed(_) => resumed += 1,
                    other => panic!("unexpected event {other:?}"),
                }
            }
            assert_eq!(devices.len(), count);
            devices
        }

        pub fn bind_all(&self, count: usize) -> Vec<reis::event::Device> {
            self.bind(
                Cap::Pointer | Cap::Button | Cap::Scroll | Cap::Keyboard,
                count,
            )
        }

        /// Waits for what is sent to every device when a capture starts and ends.
        pub fn sequence(&self, devices: usize, expected: u32) {
            for _ in 0..devices {
                let EiEvent::DeviceStartEmulating(start) = self.next_input() else {
                    panic!("a capture starts with start_emulating");
                };
                assert_eq!(start.sequence, expected);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{fs::File, io::Write};

    use reis::{
        ei,
        event::{DeviceCapability as Cap, EiEvent},
    };

    use super::{
        testing::{Client, WAIT},
        *,
    };

    /// A keymap file with `text` in it; the server never parses it.
    fn keymap(text: &str) -> Arc<Keymap> {
        let fd = nix::sys::memfd::memfd_create(c"test-keymap", nix::sys::memfd::MFdFlags::empty())
            .expect("memfd works");
        let mut file = File::from(fd);
        file.write_all(text.as_bytes())
            .expect("the keymap is written");
        Arc::new(Keymap::new(file.into(), text.len() as u32))
    }

    fn device<'a>(devices: &'a [reis::event::Device], name: &str) -> &'a reis::event::Device {
        devices
            .iter()
            .find(|d| d.name() == Some(name))
            .unwrap_or_else(|| panic!("no {name} device in {devices:?}"))
    }

    fn start(config: Config, keymap: Option<Arc<Keymap>>) -> (Server, Client) {
        let (server, fd) = Server::start(config, keymap, || {}).expect("the server starts");
        let client = Client::receiver(fd);
        (server, client)
    }

    fn all_granted() -> Config {
        Config {
            keyboard: true,
            pointer: true,
        }
    }

    /// What a client sees when it maps the keymap: the descriptor is shared with the
    /// server, so it is read from the start rather than from where the file offset is.
    fn keymap_text(keymap: &reis::event::Keymap) -> String {
        use std::os::unix::fs::FileExt;
        let mut text = vec![0; keymap.size as usize];
        File::from(keymap.fd.try_clone().expect("a duplicate"))
            .read_exact_at(&mut text, 0)
            .expect("the keymap can be read");
        String::from_utf8(text).expect("the test keymaps are text")
    }

    #[test]
    fn a_receiver_gets_a_pointer_and_a_keyboard_with_the_keymap() {
        let (_server, client) = start(all_granted(), Some(keymap("xkb one")));
        let devices = client.bind_all(2);

        let keyboard = device(&devices, "keyboard");
        assert!(keyboard.has_capability(Cap::Keyboard));
        assert!(!keyboard.has_capability(Cap::Pointer));
        let map = keyboard.keymap().expect("the keyboard carries the keymap");
        assert_eq!(map.size, 7);
        assert_eq!(keymap_text(map), "xkb one");

        let pointer = device(&devices, "pointer");
        for cap in [Cap::Pointer, Cap::Button, Cap::Scroll] {
            assert!(pointer.has_capability(cap), "{cap:?}");
        }
        assert!(pointer.keymap().is_none());
        assert!(
            devices
                .iter()
                .all(|d| d.device_type() == ei::device::DeviceType::Physical)
        );
    }

    #[test]
    fn only_what_was_granted_and_bound_is_offered() {
        // No keyboard granted: binding it gets nothing for it.
        let (_server, client) = start(
            Config {
                keyboard: false,
                pointer: true,
            },
            Some(keymap("xkb")),
        );
        let devices = client.bind_all(1);
        assert_eq!(devices[0].name(), Some("pointer"));

        // A keyboard needs a keymap to carry: it comes with the keymap, though the seat
        // offered it from the start.
        let (server, client) = start(all_granted(), None);
        let devices = client.bind_all(1);
        assert_eq!(devices[0].name(), Some("pointer"));
        server.feed().keymap(keymap("xkb late"));
        let keyboard = loop {
            if let EiEvent::DeviceAdded(added) = client.next() {
                break added.device;
            }
        };
        assert_eq!(keyboard.name(), Some("keyboard"));
        assert_eq!(
            keymap_text(keyboard.keymap().expect("a keymap")),
            "xkb late"
        );

        // A client that binds only the keyboard gets only that.
        let (_server, client) = start(all_granted(), Some(keymap("xkb")));
        let devices = client.bind(Cap::Keyboard.into(), 1);
        assert_eq!(devices[0].name(), Some("keyboard"));
    }

    #[test]
    fn a_capture_is_a_sequence_of_the_activation_id() {
        let (server, client) = start(all_granted(), Some(keymap("xkb")));
        let devices = client.bind_all(2);
        let feed = server.feed();

        feed.start(42);
        client.sequence(2, 42);
        feed.input(Input::Motion { dx: 1.5, dy: -2.0 });
        let EiEvent::PointerMotion(motion) = client.next_input() else {
            panic!("a motion");
        };
        assert_eq!((motion.dx, motion.dy), (1.5, -2.0));
        assert_eq!(&motion.device, device(&devices, "pointer"));

        feed.stop();
        for _ in 0..2 {
            assert!(matches!(
                client.next_input(),
                EiEvent::DeviceStopEmulating(_)
            ));
        }

        // The next capture is a new sequence.
        feed.start(43);
        client.sequence(2, 43);
    }

    #[test]
    fn buttons_scrolling_and_keys_go_to_the_device_that_has_them() {
        let (server, client) = start(all_granted(), Some(keymap("xkb")));
        let devices = client.bind_all(2);
        let feed = server.feed();
        feed.start(1);
        client.sequence(2, 1);

        feed.input(Input::Button {
            code: 0x110,
            pressed: true,
        });
        let EiEvent::Button(button) = client.next_input() else {
            panic!("a button");
        };
        assert_eq!(button.button, 0x110);
        assert_eq!(button.state, ei::button::ButtonState::Press);
        assert_eq!(&button.device, device(&devices, "pointer"));

        feed.input(Input::Scroll { dx: 0.0, dy: 12.0 });
        let EiEvent::ScrollDelta(scroll) = client.next_input() else {
            panic!("smooth scrolling");
        };
        assert_eq!((scroll.dx, scroll.dy), (0.0, 12.0));

        feed.input(Input::ScrollDiscrete { dx: 0, dy: -120 });
        let EiEvent::ScrollDiscrete(discrete) = client.next_input() else {
            panic!("a wheel click");
        };
        assert_eq!((discrete.discrete_dx, discrete.discrete_dy), (0, -120));

        feed.input(Input::ScrollStop { x: false, y: true });
        let EiEvent::ScrollStop(stop) = client.next_input() else {
            panic!("a scroll stop");
        };
        assert_eq!((stop.x, stop.y), (false, true));

        feed.input(Input::Key {
            code: 30,
            pressed: true,
        });
        let EiEvent::KeyboardKey(key) = client.next_input() else {
            panic!("a key");
        };
        assert_eq!(key.key, 30);
        assert_eq!(key.state, ei::keyboard::KeyState::Press);
        assert_eq!(&key.device, device(&devices, "keyboard"));
    }

    #[test]
    fn what_the_app_holds_is_lifted_when_the_capture_ends() {
        let (server, client) = start(all_granted(), Some(keymap("xkb")));
        client.bind_all(2);
        let feed = server.feed();
        feed.start(1);
        client.sequence(2, 1);

        feed.input(Input::Key {
            code: 30,
            pressed: true,
        });
        feed.input(Input::Key {
            code: 31,
            pressed: true,
        });
        feed.input(Input::Key {
            code: 31,
            pressed: false,
        });
        feed.input(Input::Button {
            code: 0x110,
            pressed: true,
        });
        feed.stop();

        let mut keys = Vec::new();
        let mut buttons = Vec::new();
        let mut stopped = 0;
        while stopped < 2 {
            match client.next_input() {
                EiEvent::KeyboardKey(k) => keys.push((k.key, k.state)),
                EiEvent::Button(b) => buttons.push((b.button, b.state)),
                EiEvent::DeviceStopEmulating(_) => stopped += 1,
                other => panic!("unexpected {other:?}"),
            }
        }
        use ei::keyboard::KeyState::{Press, Released};
        // Key 31 was released by the user; key 30 is lifted by the server, before the stop.
        assert_eq!(
            keys,
            [(30, Press), (31, Press), (31, Released), (30, Released)]
        );
        assert_eq!(
            buttons,
            [
                (0x110, ei::button::ButtonState::Press),
                (0x110, ei::button::ButtonState::Released)
            ]
        );
    }

    #[test]
    fn input_outside_a_capture_and_stray_releases_are_dropped() {
        let (server, client) = start(all_granted(), Some(keymap("xkb")));
        client.bind_all(2);
        let feed = server.feed();

        // Before any capture.
        feed.input(Input::Motion { dx: 9.0, dy: 9.0 });
        feed.input(Input::Key {
            code: 1,
            pressed: true,
        });
        feed.start(5);
        client.sequence(2, 5);

        // A key that went down before the capture comes up during it.
        feed.input(Input::Key {
            code: 30,
            pressed: false,
        });
        feed.input(Input::Motion { dx: 1.0, dy: 1.0 });
        let EiEvent::PointerMotion(motion) = client.next_input() else {
            panic!("the first thing the app sees is the motion inside the capture");
        };
        assert_eq!((motion.dx, motion.dy), (1.0, 1.0));

        // After the capture.
        feed.stop();
        for _ in 0..2 {
            assert!(matches!(
                client.next_input(),
                EiEvent::DeviceStopEmulating(_)
            ));
        }
        feed.input(Input::Motion { dx: 7.0, dy: 7.0 });
        feed.start(6);
        client.sequence(2, 6);
    }

    #[test]
    fn modifiers_are_not_sent_to_a_client_that_only_speaks_version_one_of_the_keyboard() {
        // The test client is reis's, which announces `ei_keyboard` version 1; `modifiers`
        // is version 2, and sending it would be a protocol error.
        let (server, client) = start(all_granted(), Some(keymap("xkb")));
        client.bind_all(2);
        let feed = server.feed();
        feed.start(1);
        client.sequence(2, 1);
        feed.input(Input::Modifiers {
            depressed: 1,
            latched: 2,
            locked: 4,
            group: 1,
        });
        feed.input(Input::Key {
            code: 30,
            pressed: true,
        });
        let EiEvent::KeyboardKey(key) = client.next_input() else {
            panic!("the key is the first thing the client sees");
        };
        assert_eq!(key.key, 30);
    }

    #[test]
    fn a_device_bound_during_a_capture_joins_it() {
        let (server, client) = start(all_granted(), Some(keymap("xkb")));
        let feed = server.feed();
        feed.start(9);
        // The seat is announced; the client binds after the capture began.
        let devices = {
            let EiEvent::SeatAdded(seat) = client.next() else {
                panic!("the seat");
            };
            seat.seat
                .bind_capabilities(Cap::Pointer | Cap::Button | Cap::Scroll);
            client.context.flush().expect("flushed");
            let mut devices = Vec::new();
            loop {
                match client.next() {
                    EiEvent::DeviceAdded(added) => devices.push(added.device),
                    EiEvent::DeviceResumed(_) => break,
                    other => panic!("unexpected event {other:?}"),
                }
            }
            devices
        };
        assert_eq!(devices.len(), 1);
        client.sequence(1, 9);
    }

    #[test]
    fn a_new_keymap_replaces_the_keyboard() {
        let (server, client) = start(all_granted(), Some(keymap("xkb one")));
        client.bind_all(2);
        server.feed().keymap(keymap("xkb two"));

        let mut removed = false;
        let mut added = None;
        while added.is_none() {
            match client.next() {
                EiEvent::DeviceRemoved(r) => {
                    assert_eq!(r.device.name(), Some("keyboard"));
                    removed = true;
                }
                EiEvent::DeviceAdded(a) => added = Some(a.device),
                EiEvent::DeviceResumed(_) => {}
                other => panic!("unexpected {other:?}"),
            }
        }
        assert!(removed, "the old keyboard goes before the new one comes");
        let keyboard = added.expect("a keyboard");
        assert_eq!(keymap_text(keyboard.keymap().expect("a keymap")), "xkb two");
    }

    #[test]
    fn a_sender_context_is_refused() {
        let (_server, fd) =
            Server::start(all_granted(), Some(keymap("xkb")), || {}).expect("it starts");
        let client = Client::connect(fd, ei::handshake::ContextType::Sender);
        loop {
            if let EiEvent::Disconnected(d) = client.next() {
                assert_eq!(d.reason, ei::connection::DisconnectReason::Mode);
                break;
            }
        }
    }

    #[test]
    fn a_client_that_goes_is_reported_and_closing_the_server_is_not() {
        let watched = || {
            let (told, lost) = mpsc::channel();
            let (server, fd) = Server::start(all_granted(), None, move || {
                let _ = told.send(());
            })
            .expect("it starts");
            let socket = UnixStream::from(fd.try_clone().expect("a duplicate"));
            let client = Client::receiver(fd);
            // The seat is there once the server has taken the client in.
            assert!(matches!(client.next(), EiEvent::SeatAdded(_)));
            (server, socket, client, lost)
        };

        let (server, socket, _client, lost) = watched();
        socket
            .shutdown(std::net::Shutdown::Both)
            .expect("the connection is shut down");
        lost.recv_timeout(WAIT).expect("the loss is reported");
        assert!(!server.feed().alive());

        let (server, _socket, _client, lost) = watched();
        drop(server);
        assert!(lost.recv_timeout(WAIT).is_err(), "closing is not a loss");
    }

    #[test]
    fn dropping_the_server_disconnects_the_client() {
        let (server, client) = start(all_granted(), Some(keymap("xkb")));
        client.bind_all(2);
        drop(server);
        loop {
            if let EiEvent::Disconnected(d) = client.next() {
                assert_eq!(d.reason, ei::connection::DisconnectReason::Disconnected);
                break;
            }
        }
    }
}
