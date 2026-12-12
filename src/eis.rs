//! An EIS server (libei's server side) for one remote-desktop session: the file descriptor
//! `RemoteDesktop.ConnectToEIS` hands to the app is one end of a socket pair, and a thread
//! here serves the other end, translating what the client sends into calls on a [`Sink`]
//! (in production the session's [`Injector`]). Receiver contexts, which is what `InputCapture`
//! clients are, are served by `input_capture::eis`.
//!
//! # What the client sees
//!
//! A sender context gets one seat, offering what the user granted:
//!
//! - a keyboard (and `ei_text`, which the injector can type by keysym) that carries the
//!   compositor's keymap, when the session may use the keyboard;
//! - a relative pointer, and an absolute pointer whose regions are the [`Region`]s the
//!   session may reach, when it may use the pointer. Each pointer device also has the
//!   button and scroll capabilities the client bound, and so does a device of their own when
//!   it bound those without any pointer.
//!
//! There is no touchscreen: the compositor cannot inject touch points. The devices are made
//! when the client binds the seat's capabilities, and are resumed at once (the user already
//! agreed in the portal dialog). Receiver contexts are refused: this server only injects.
//!
//! # Following the session
//!
//! The thread ends, and so disconnects the client, when the [`Server`] is dropped, which is
//! what closing the session (or the compositor ending its cast) does. Whatever keys and
//! buttons the client holds are released then, and also when it disconnects, releases a
//! device or stops emulating on it. When the compositor changes the keymap the keyboard
//! device is removed and made again with the new one, as libei clients expect.
//!
//! # Coordinates
//!
//! Regions use the compositor's logical layout, shifted so that it starts at the origin (EI
//! offsets cannot be negative). The client sends absolute positions in that space; the one
//! region a position falls in names the output, and the position inside it is what reaches
//! the injector. A position outside every region is dropped, as libeis does.

use std::{
    collections::{BTreeSet, HashMap},
    io,
    os::{fd::OwnedFd, unix::net::UnixStream},
    sync::{Arc, mpsc},
    thread::JoinHandle,
};

use calloop::{
    EventLoop, LoopSignal, PostAction,
    channel::{self, Channel, Event as ChannelEvent, Sender},
};
use reis::{
    calloop::{EisRequestSource, EisRequestSourceEvent},
    eis::{
        self,
        button::ButtonState,
        connection::DisconnectReason,
        device::DeviceType,
        handshake::ContextType,
        keyboard::{KeyState, KeymapType},
    },
    enumflags2::{BitFlags, make_bitflags},
    request::{Connection, Device, DeviceCapability, EisRequest, Seat},
};
use xkbcommon::xkb;

use crate::virtual_input::{Axis, Injector, Keymap, KeymapWatcher};

type Capabilities = BitFlags<DeviceCapability>;

/// What a libei wheel click is worth in `v120` units.
const CLICK: i32 = 120;

/// Where input from the client goes: the compositor's virtual devices, or a recorder in
/// tests. Every call is delivered in order and returns at once.
pub trait Sink: Send + Sync {
    fn key(&self, code: u32, pressed: bool);
    fn keysym(&self, keysym: u32, pressed: bool);
    fn pointer_motion(&self, dx: f64, dy: f64);
    /// Moves to (`x`, `y`) in a space of `width` × `height` that covers `output`.
    fn pointer_motion_absolute(&self, output: &str, x: f64, y: f64, width: f64, height: f64);
    fn button(&self, code: u32, pressed: bool);
    /// Smooth scrolling in pixels.
    fn scroll(&self, dx: f64, dy: f64);
    fn scroll_stop(&self, horizontal: bool, vertical: bool);
    /// Whole wheel clicks.
    fn scroll_discrete(&self, axis: Axis, steps: i32);
    /// See [`Injector::watch_keymap`].
    fn watch_keymap(&self, watcher: KeymapWatcher) -> Option<Arc<Keymap>>;
}

impl Sink for Injector {
    fn key(&self, code: u32, pressed: bool) {
        Injector::key(self, code, pressed);
    }

    fn keysym(&self, keysym: u32, pressed: bool) {
        Injector::keysym(self, keysym, pressed);
    }

    fn pointer_motion(&self, dx: f64, dy: f64) {
        Injector::pointer_motion(self, dx, dy);
    }

    fn pointer_motion_absolute(&self, output: &str, x: f64, y: f64, width: f64, height: f64) {
        Injector::pointer_motion_absolute(self, Some(output), x, y, width, height);
    }

    fn button(&self, code: u32, pressed: bool) {
        Injector::button(self, code, pressed);
    }

    fn scroll(&self, dx: f64, dy: f64) {
        Injector::scroll(self, dx, dy, false);
    }

    fn scroll_stop(&self, horizontal: bool, vertical: bool) {
        Injector::scroll_stop(self, horizontal, vertical);
    }

    fn scroll_discrete(&self, axis: Axis, steps: i32) {
        Injector::scroll_discrete(self, axis, steps);
    }

    fn watch_keymap(&self, watcher: KeymapWatcher) -> Option<Arc<Keymap>> {
        Injector::watch_keymap(self, watcher)
    }
}

/// A monitor the absolute pointer reaches, in the layout EI clients address.
#[derive(Clone, Debug, PartialEq)]
pub struct Region {
    /// The connector the [`Sink`] moves over.
    pub output: String,
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
    /// The monitor's scale, which EI calls the physical scale of the region.
    pub scale: f32,
    /// Ties the region to the screen-cast stream of the same monitor.
    pub mapping_id: Option<String>,
}

/// What the session may do.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Config {
    pub keyboard: bool,
    pub pointer: bool,
    /// Where the absolute pointer may go; without any it is not offered.
    pub regions: Vec<Region>,
}

impl Config {
    /// What the seat offers; a keyboard needs a keymap to carry.
    fn capabilities(&self, has_keymap: bool) -> Capabilities {
        let mut offered = Capabilities::empty();
        if self.keyboard && has_keymap {
            offered |= KEYS;
        }
        if self.pointer {
            offered |= make_bitflags!(DeviceCapability::{Pointer | Button | Scroll});
            if !self.regions.is_empty() {
                offered |= DeviceCapability::PointerAbsolute;
            }
        }
        offered
    }
}

const KEYS: Capabilities = make_bitflags!(DeviceCapability::{Keyboard | Text});
const WHEEL: Capabilities = make_bitflags!(DeviceCapability::{Button | Scroll});
const POINTERS: Capabilities = make_bitflags!(DeviceCapability::{Pointer | PointerAbsolute});

// What the client sends

/// A kind of device the server makes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Kind {
    Keyboard,
    Pointer,
    Absolute,
    /// Buttons and scrolling bound without any pointer.
    Wheel,
}

impl Kind {
    const ALL: [Kind; 4] = [Kind::Keyboard, Kind::Pointer, Kind::Absolute, Kind::Wheel];

    fn name(self) -> &'static str {
        match self {
            Kind::Keyboard => "keyboard",
            Kind::Pointer => "pointer",
            Kind::Absolute => "absolute pointer",
            Kind::Wheel => "wheel",
        }
    }

    /// The capabilities this device has when the client has bound `bound`; none when the
    /// client does not want such a device.
    fn wanted(self, bound: Capabilities) -> Capabilities {
        let extras = bound & WHEEL;
        let pointer = |capability: DeviceCapability| {
            if bound.contains(capability) {
                extras | capability
            } else {
                Capabilities::empty()
            }
        };
        match self {
            Kind::Keyboard => bound & KEYS,
            Kind::Pointer => pointer(DeviceCapability::Pointer),
            Kind::Absolute => pointer(DeviceCapability::PointerAbsolute),
            Kind::Wheel if bound.intersects(POINTERS) => Capabilities::empty(),
            Kind::Wheel => extras,
        }
    }
}

/// One event of a device, in the sink's terms.
#[derive(Clone, Debug, PartialEq)]
enum Input {
    Key {
        code: u32,
        pressed: bool,
    },
    Keysym {
        keysym: u32,
        pressed: bool,
    },
    Text(String),
    Motion {
        dx: f64,
        dy: f64,
    },
    Absolute {
        x: f64,
        y: f64,
    },
    Button {
        code: u32,
        pressed: bool,
    },
    Scroll {
        dx: f64,
        dy: f64,
    },
    ScrollStop {
        horizontal: bool,
        vertical: bool,
    },
    /// In `v120` units.
    ScrollDiscrete {
        dx: i32,
        dy: i32,
    },
}

/// The device and event of an input request; `None` for every other request.
fn input(request: EisRequest) -> Option<(Device, Input)> {
    Some(match request {
        EisRequest::KeyboardKey(k) => (
            k.device,
            Input::Key {
                code: k.key,
                pressed: k.state == KeyState::Press,
            },
        ),
        EisRequest::TextKeysym(t) => (
            t.device,
            Input::Keysym {
                keysym: t.keysym,
                pressed: t.state == KeyState::Press,
            },
        ),
        EisRequest::TextUtf8(t) => (t.device, Input::Text(t.text)),
        EisRequest::PointerMotion(m) => (
            m.device,
            Input::Motion {
                dx: m.dx.into(),
                dy: m.dy.into(),
            },
        ),
        EisRequest::PointerMotionAbsolute(m) => (
            m.device,
            Input::Absolute {
                x: m.dx_absolute.into(),
                y: m.dy_absolute.into(),
            },
        ),
        EisRequest::Button(b) => (
            b.device,
            Input::Button {
                code: b.button,
                pressed: b.state == ButtonState::Press,
            },
        ),
        EisRequest::ScrollDelta(s) => (
            s.device,
            Input::Scroll {
                dx: s.dx.into(),
                dy: s.dy.into(),
            },
        ),
        // The compositor's pointer protocol has no cancel: both end the gesture.
        EisRequest::ScrollStop(s) => (
            s.device,
            Input::ScrollStop {
                horizontal: s.x,
                vertical: s.y,
            },
        ),
        EisRequest::ScrollCancel(s) => (
            s.device,
            Input::ScrollStop {
                horizontal: s.x,
                vertical: s.y,
            },
        ),
        EisRequest::ScrollDiscrete(s) => (
            s.device,
            Input::ScrollDiscrete {
                dx: s.discrete_dx,
                dy: s.discrete_dy,
            },
        ),
        _ => return None,
    })
}

// Translating it

/// What a device holds down.
#[derive(Default)]
struct Held {
    keys: BTreeSet<u32>,
    keysyms: BTreeSet<u32>,
    buttons: BTreeSet<u32>,
}

/// The region of `regions` that `x`, `y` is in. A position on a region's far edge is in it
/// too, unless another region has it properly, so that the whole layout can be addressed.
fn region_at(regions: &[Region], x: f64, y: f64) -> Option<&Region> {
    let inside = |r: &Region, closed: bool| {
        let within = |v: f64, start: u32, len: u32| {
            let (start, end) = (f64::from(start), f64::from(start) + f64::from(len));
            v >= start && if closed { v <= end } else { v < end }
        };
        within(x, r.x, r.width) && within(y, r.y, r.height)
    };
    regions
        .iter()
        .find(|r| inside(r, false))
        .or_else(|| regions.iter().find(|r| inside(r, true)))
}

/// Turns device events into [`Sink`] calls, remembering what is held down.
struct Translator {
    sink: Arc<dyn Sink>,
    regions: Vec<Region>,
    held: HashMap<Kind, Held>,
    /// Wheel movement short of a click, horizontal then vertical, that the next event adds to.
    remainder: [i32; 2],
}

impl Translator {
    fn new(sink: Arc<dyn Sink>, regions: Vec<Region>) -> Self {
        Self {
            sink,
            regions,
            held: HashMap::new(),
            remainder: [0; 2],
        }
    }

    fn apply(&mut self, kind: Kind, input: Input) {
        let held = self.held.entry(kind).or_default();
        match input {
            Input::Key { code, pressed } => {
                set(&mut held.keys, code, pressed);
                self.sink.key(code, pressed);
            }
            Input::Keysym { keysym, pressed } => {
                set(&mut held.keysyms, keysym, pressed);
                self.sink.keysym(keysym, pressed);
            }
            Input::Text(text) => {
                for c in text.chars() {
                    // Older libxkbcommon maps NUL to the Unicode keysym 0x1000000
                    // instead of NoSymbol, so it is skipped here by hand.
                    let keysym = match c {
                        '\0' => 0,
                        c => xkb::utf32_to_keysym(c.into()).raw(),
                    };
                    if keysym == 0 {
                        log::debug!("no keysym for {c:?}: dropped from typed text");
                        continue;
                    }
                    self.sink.keysym(keysym, true);
                    self.sink.keysym(keysym, false);
                }
            }
            Input::Motion { dx, dy } => self.sink.pointer_motion(dx, dy),
            Input::Absolute { x, y } => match region_at(&self.regions, x, y) {
                Some(r) => self.sink.pointer_motion_absolute(
                    &r.output,
                    x - f64::from(r.x),
                    y - f64::from(r.y),
                    f64::from(r.width),
                    f64::from(r.height),
                ),
                None => log::debug!("absolute motion to ({x}, {y}) is outside every region"),
            },
            Input::Button { code, pressed } => {
                set(&mut held.buttons, code, pressed);
                self.sink.button(code, pressed);
            }
            Input::Scroll { dx, dy } => self.sink.scroll(dx, dy),
            Input::ScrollStop {
                horizontal,
                vertical,
            } => self.sink.scroll_stop(horizontal, vertical),
            Input::ScrollDiscrete { dx, dy } => {
                self.discrete(Axis::Horizontal, 0, dx);
                self.discrete(Axis::Vertical, 1, dy);
            }
        }
    }

    /// Wheel movement of `v120` units along `axis`, whose remainder is at `slot`. The sink
    /// takes whole clicks, so finer wheels add up until they make one.
    fn discrete(&mut self, axis: Axis, slot: usize, v120: i32) {
        let total = self.remainder[slot].saturating_add(v120);
        self.remainder[slot] = total % CLICK;
        if total / CLICK != 0 {
            self.sink.scroll_discrete(axis, total / CLICK);
        }
    }

    /// Lifts what `kind` holds down.
    fn release(&mut self, kind: Kind) {
        let Some(held) = self.held.remove(&kind) else {
            return;
        };
        for code in held.keys {
            self.sink.key(code, false);
        }
        for keysym in held.keysyms {
            self.sink.keysym(keysym, false);
        }
        for code in held.buttons {
            self.sink.button(code, false);
        }
    }

    fn release_all(&mut self) {
        for kind in Kind::ALL {
            self.release(kind);
        }
    }
}

fn set(held: &mut BTreeSet<u32>, code: u32, pressed: bool) {
    if pressed {
        held.insert(code);
    } else {
        held.remove(&code);
    }
}

// The thread

/// What the server thread is told besides what the client sends.
enum Message {
    Keymap(Arc<Keymap>),
    Stop,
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
    translator: Translator,
}

impl Client {
    fn kind_of(&self, device: &Device) -> Option<Kind> {
        self.devices
            .iter()
            .find(|live| &live.device == device)
            .map(|live| live.kind)
    }

    /// Removes the device of `kind`, if there is one, lifting what it holds.
    fn remove(&mut self, kind: Kind) {
        if let Some(at) = self.devices.iter().position(|live| live.kind == kind) {
            self.translator.release(kind);
            self.devices.remove(at).device.remove();
        }
    }
}

/// Everything the thread works on.
struct Thread {
    config: Config,
    keymap: Option<Arc<Keymap>>,
    sink: Arc<dyn Sink>,
    client: Option<Client>,
    stop: LoopSignal,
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
        if connection.context_type() != ContextType::Sender {
            connection.disconnected(
                DisconnectReason::Mode,
                Some("this server only takes sender contexts"),
            );
            return self.finish();
        }
        let seat = connection.add_seat(
            Some("seat0"),
            self.config.capabilities(self.keymap.is_some()),
        );
        self.client = Some(Client {
            connection: connection.clone(),
            seat,
            bound: Capabilities::empty(),
            devices: Vec::new(),
            translator: Translator::new(self.sink.clone(), self.config.regions.clone()),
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
                if let Some(kind) = client.kind_of(&closed.device) {
                    client.remove(kind);
                }
            }
            EisRequest::DeviceStopEmulating(stop) => {
                if let Some(kind) = client.kind_of(&stop.device) {
                    client.translator.release(kind);
                }
            }
            other => {
                if let Some((device, event)) = input(other)
                    && let Some(kind) = client.kind_of(&device)
                {
                    client.translator.apply(kind, event);
                }
            }
        }
        self.flush();
        PostAction::Continue
    }

    /// Makes the devices the client's bound capabilities call for, and replaces those whose
    /// capabilities changed.
    fn sync_devices(&mut self) {
        let Some(client) = self.client.as_mut() else {
            return;
        };
        for kind in Kind::ALL {
            let wanted = kind.wanted(client.bound);
            match client.devices.iter().find(|live| live.kind == kind) {
                Some(live) if live.caps == wanted => continue,
                Some(_) => client.remove(kind),
                None => {}
            }
            if !wanted.is_empty() {
                let device = add_device(client, &self.config, self.keymap.as_deref(), kind, wanted);
                client.devices.push(Live {
                    kind,
                    caps: wanted,
                    device,
                });
            }
        }
    }

    /// The compositor switched keymaps: the keyboard is made again so that it carries it.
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

    fn flush(&self) {
        if let Some(client) = &self.client
            && let Err(e) = client.connection.flush()
        {
            log::debug!("cannot send to the EI client: {e}");
        }
    }

    /// The session is over: the client is told, and what it holds is lifted.
    fn stop(&mut self) {
        if let Some(client) = &self.client {
            client
                .connection
                .disconnected(DisconnectReason::Disconnected, None);
        }
        self.finish();
    }

    /// Ends the thread's loop, after lifting what the client holds.
    fn finish(&mut self) -> PostAction {
        if let Some(mut client) = self.client.take() {
            client.translator.release_all();
        }
        self.stop.stop();
        PostAction::Remove
    }
}

/// Announces a device of `kind` with `caps`, and resumes it.
fn add_device(
    client: &Client,
    config: &Config,
    keymap: Option<&Keymap>,
    kind: Kind,
    caps: Capabilities,
) -> Device {
    let mapping_ids = client.connection.interface_version("ei_device") >= Some(2);
    let device = client
        .seat
        .add_device(Some(kind.name()), DeviceType::Virtual, caps, |device| {
            if caps.contains(DeviceCapability::Keyboard)
                && let Some(keymap) = keymap
                && let Some(keyboard) = device.interface::<eis::Keyboard>()
            {
                keyboard.keymap(KeymapType::Xkb, keymap.size(), keymap.fd());
            }
            if kind == Kind::Absolute {
                for r in &config.regions {
                    if mapping_ids && let Some(id) = &r.mapping_id {
                        device.device().region_mapping_id(id);
                    }
                    device.device().region(r.x, r.y, r.width, r.height, r.scale);
                }
            }
        });
    device.resumed();
    device
}

/// A running EIS server. Dropping it disconnects the client and waits for the thread.
pub struct Server {
    messages: Sender<Message>,
    thread: Option<JoinHandle<()>>,
}

impl Server {
    /// Starts serving one client. The returned descriptor is the client's end of the
    /// connection, to hand to the app.
    pub fn start(config: Config, sink: Arc<dyn Sink>) -> io::Result<(Self, OwnedFd)> {
        let (server_end, client_end) = UnixStream::pair()?;
        let (messages, channel) = channel::channel();
        let watcher = messages.clone();
        let keymap = sink.watch_keymap(Box::new(move |keymap| {
            watcher.send(Message::Keymap(keymap.clone())).is_ok()
        }));
        let (ready_tx, ready_rx) = mpsc::channel();
        let thread = std::thread::Builder::new()
            .name("eis".into())
            .spawn(move || {
                let start = Start {
                    config,
                    keymap,
                    sink,
                };
                serve(start, server_end, channel, &ready_tx);
            })?;
        match ready_rx.recv() {
            Ok(Ok(())) => Ok((
                Self {
                    messages,
                    thread: Some(thread),
                },
                client_end.into(),
            )),
            Ok(Err(e)) => Err(e),
            Err(_) => Err(io::Error::other("the EIS thread ended while starting")),
        }
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        // The keymap watcher keeps a sender alive in the injector, so closing the channel
        // would not end the thread: it is told to.
        let _ = self.messages.send(Message::Stop);
        if let Some(thread) = self.thread.take()
            && thread.join().is_err()
        {
            log::warn!("the EIS thread panicked");
        }
    }
}

/// What [`serve`] builds its [`Thread`] from.
struct Start {
    config: Config,
    keymap: Option<Arc<Keymap>>,
    sink: Arc<dyn Sink>,
}

fn serve(
    start: Start,
    socket: UnixStream,
    messages: Channel<Message>,
    ready: &mpsc::Sender<io::Result<()>>,
) {
    let mut event_loop = match EventLoop::<Thread>::try_new() {
        Ok(event_loop) => event_loop,
        Err(e) => {
            let _ = ready.send(Err(io::Error::other(e)));
            return;
        }
    };
    let mut thread = Thread {
        config: start.config,
        keymap: start.keymap,
        sink: start.sink,
        client: None,
        stop: event_loop.get_signal(),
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
                .insert_source(messages, |event, _, thread| match event {
                    ChannelEvent::Msg(Message::Keymap(keymap)) => thread.keymap_changed(keymap),
                    ChannelEvent::Msg(Message::Stop) | ChannelEvent::Closed => thread.stop(),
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
    // Reached by an error as well as by the client leaving: nothing stays held.
    thread.finish();
}

#[cfg(test)]
mod tests {
    use std::{fs::File, io::Write, sync::Mutex, time::Duration};

    use reis::{
        ei,
        event::{DeviceCapability as Cap, EiEvent},
    };

    use super::*;

    /// How long a test waits for something that must happen.
    const WAIT: Duration = Duration::from_secs(10);

    #[derive(Clone, Debug, PartialEq)]
    enum Call {
        Key(u32, bool),
        Keysym(u32, bool),
        Motion(f64, f64),
        Absolute(String, f64, f64, f64, f64),
        Button(u32, bool),
        Scroll(f64, f64),
        ScrollStop(bool, bool),
        Discrete(Axis, i32),
    }

    /// A sink that records what it is given.
    struct Recorder {
        calls: Mutex<mpsc::Sender<Call>>,
        keymap: Mutex<Option<Arc<Keymap>>>,
        watchers: Mutex<Vec<KeymapWatcher>>,
    }

    impl Recorder {
        fn new(keymap: Option<Arc<Keymap>>) -> (Arc<Self>, mpsc::Receiver<Call>) {
            let (calls, received) = mpsc::channel();
            let recorder = Arc::new(Self {
                calls: Mutex::new(calls),
                keymap: Mutex::new(keymap),
                watchers: Mutex::new(Vec::new()),
            });
            (recorder, received)
        }

        fn record(&self, call: Call) {
            self.calls
                .lock()
                .expect("the recorder is not poisoned")
                .send(call)
                .expect("the test still listens");
        }

        /// The compositor changes its keymap.
        fn publish(&self, keymap: Arc<Keymap>) {
            *self.keymap.lock().expect("not poisoned") = Some(keymap.clone());
            self.watchers
                .lock()
                .expect("not poisoned")
                .retain_mut(|watcher| watcher(&keymap));
        }
    }

    impl Sink for Recorder {
        fn key(&self, code: u32, pressed: bool) {
            self.record(Call::Key(code, pressed));
        }
        fn keysym(&self, keysym: u32, pressed: bool) {
            self.record(Call::Keysym(keysym, pressed));
        }
        fn pointer_motion(&self, dx: f64, dy: f64) {
            self.record(Call::Motion(dx, dy));
        }
        fn pointer_motion_absolute(&self, output: &str, x: f64, y: f64, width: f64, height: f64) {
            self.record(Call::Absolute(output.into(), x, y, width, height));
        }
        fn button(&self, code: u32, pressed: bool) {
            self.record(Call::Button(code, pressed));
        }
        fn scroll(&self, dx: f64, dy: f64) {
            self.record(Call::Scroll(dx, dy));
        }
        fn scroll_stop(&self, horizontal: bool, vertical: bool) {
            self.record(Call::ScrollStop(horizontal, vertical));
        }
        fn scroll_discrete(&self, axis: Axis, steps: i32) {
            self.record(Call::Discrete(axis, steps));
        }
        fn watch_keymap(&self, watcher: KeymapWatcher) -> Option<Arc<Keymap>> {
            self.watchers.lock().expect("not poisoned").push(watcher);
            self.keymap.lock().expect("not poisoned").clone()
        }
    }

    /// A keymap file with `text` in it; the server never parses it.
    fn keymap(text: &str) -> Arc<Keymap> {
        let fd = nix::sys::memfd::memfd_create(c"test-keymap", nix::sys::memfd::MFdFlags::empty())
            .expect("memfd works");
        let mut file = File::from(fd);
        file.write_all(text.as_bytes())
            .expect("the keymap is written");
        Arc::new(Keymap::new(file.into(), text.len() as u32))
    }

    fn region(output: &str, x: u32, y: u32, width: u32, height: u32) -> Region {
        Region {
            output: output.into(),
            x,
            y,
            width,
            height,
            scale: 1.0,
            mapping_id: None,
        }
    }

    /// Two monitors side by side, the second one shorter.
    fn layout() -> Vec<Region> {
        vec![
            Region {
                mapping_id: Some("stream-0".into()),
                ..region("HDMI-A-1", 0, 0, 1920, 1080)
            },
            Region {
                mapping_id: Some("stream-1".into()),
                ..region("DP-2", 1920, 0, 1280, 720)
            },
        ]
    }

    // Pure translation

    fn translator(regions: Vec<Region>) -> (Translator, mpsc::Receiver<Call>) {
        let (recorder, calls) = Recorder::new(None);
        (Translator::new(recorder, regions), calls)
    }

    fn drain(calls: &mpsc::Receiver<Call>) -> Vec<Call> {
        calls.try_iter().collect()
    }

    #[test]
    fn the_region_holding_a_position_names_the_output_and_the_place_in_it() {
        let (mut t, calls) = translator(layout());
        t.apply(
            Kind::Absolute,
            Input::Absolute {
                x: 2000.5,
                y: 100.0,
            },
        );
        t.apply(Kind::Absolute, Input::Absolute { x: 10.0, y: 1079.0 });
        assert_eq!(
            drain(&calls),
            [
                Call::Absolute("DP-2".into(), 80.5, 100.0, 1280.0, 720.0),
                Call::Absolute("HDMI-A-1".into(), 10.0, 1079.0, 1920.0, 1080.0),
            ]
        );
    }

    #[test]
    fn a_position_in_no_region_is_dropped() {
        let (mut t, calls) = translator(layout());
        // Below the shorter monitor, past the layout, and before it.
        for (x, y) in [(2000.0, 900.0), (4000.0, 10.0), (-1.0, 0.0)] {
            t.apply(Kind::Absolute, Input::Absolute { x, y });
        }
        assert_eq!(drain(&calls), []);
    }

    #[test]
    fn the_far_edge_of_the_layout_is_still_addressable() {
        let (mut t, calls) = translator(layout());
        t.apply(
            Kind::Absolute,
            Input::Absolute {
                x: 3200.0,
                y: 720.0,
            },
        );
        // The seam between two monitors belongs to the one it starts.
        t.apply(Kind::Absolute, Input::Absolute { x: 1920.0, y: 0.0 });
        assert_eq!(
            drain(&calls),
            [
                Call::Absolute("DP-2".into(), 1280.0, 720.0, 1280.0, 720.0),
                Call::Absolute("DP-2".into(), 0.0, 0.0, 1280.0, 720.0),
            ]
        );
    }

    #[test]
    fn keys_and_buttons_held_by_a_device_are_lifted_with_it() {
        let (mut t, calls) = translator(Vec::new());
        t.apply(
            Kind::Keyboard,
            Input::Key {
                code: 30,
                pressed: true,
            },
        );
        t.apply(
            Kind::Keyboard,
            Input::Key {
                code: 31,
                pressed: true,
            },
        );
        t.apply(
            Kind::Keyboard,
            Input::Key {
                code: 31,
                pressed: false,
            },
        );
        t.apply(
            Kind::Keyboard,
            Input::Keysym {
                keysym: 0x61,
                pressed: true,
            },
        );
        t.apply(
            Kind::Pointer,
            Input::Button {
                code: 272,
                pressed: true,
            },
        );
        t.apply(
            Kind::Absolute,
            Input::Button {
                code: 273,
                pressed: true,
            },
        );
        drain(&calls);

        t.release(Kind::Keyboard);
        assert_eq!(
            drain(&calls),
            [Call::Key(30, false), Call::Keysym(0x61, false)]
        );
        t.release(Kind::Keyboard);
        assert_eq!(drain(&calls), [], "nothing is lifted twice");

        t.release_all();
        assert_eq!(
            drain(&calls),
            [Call::Button(272, false), Call::Button(273, false)]
        );
    }

    #[test]
    fn wheel_clicks_are_whole_and_finer_movement_adds_up() {
        let (mut t, calls) = translator(Vec::new());
        t.apply(Kind::Pointer, Input::ScrollDiscrete { dx: 0, dy: 120 });
        t.apply(Kind::Pointer, Input::ScrollDiscrete { dx: -240, dy: -120 });
        for _ in 0..3 {
            t.apply(Kind::Pointer, Input::ScrollDiscrete { dx: 0, dy: 50 });
        }
        assert_eq!(
            drain(&calls),
            [
                Call::Discrete(Axis::Vertical, 1),
                Call::Discrete(Axis::Horizontal, -2),
                Call::Discrete(Axis::Vertical, -1),
                // 50 + 50 + 50 = 150: one click, 30 left over.
                Call::Discrete(Axis::Vertical, 1),
            ]
        );
        t.apply(Kind::Pointer, Input::ScrollDiscrete { dx: 0, dy: 90 });
        assert_eq!(drain(&calls), [Call::Discrete(Axis::Vertical, 1)]);
    }

    #[test]
    fn smooth_scrolling_motion_and_stops_pass_through() {
        let (mut t, calls) = translator(Vec::new());
        t.apply(Kind::Pointer, Input::Motion { dx: 1.5, dy: -2.0 });
        t.apply(Kind::Pointer, Input::Scroll { dx: 0.0, dy: 7.5 });
        t.apply(
            Kind::Pointer,
            Input::ScrollStop {
                horizontal: false,
                vertical: true,
            },
        );
        assert_eq!(
            drain(&calls),
            [
                Call::Motion(1.5, -2.0),
                Call::Scroll(0.0, 7.5),
                Call::ScrollStop(false, true),
            ]
        );
    }

    #[test]
    fn typed_text_becomes_keysym_taps() {
        let (mut t, calls) = translator(Vec::new());
        t.apply(Kind::Keyboard, Input::Text("aé€\u{0}".into()));
        assert_eq!(
            drain(&calls),
            [
                Call::Keysym(0x61, true),
                Call::Keysym(0x61, false),
                Call::Keysym(0xe9, true),
                Call::Keysym(0xe9, false),
                // The euro sign has a keysym of its own.
                Call::Keysym(0x20ac, true),
                Call::Keysym(0x20ac, false),
            ],
            "NUL has no keysym and is skipped"
        );
    }

    #[test]
    fn devices_follow_what_the_client_binds() {
        use DeviceCapability::*;
        let kinds = |bound: Capabilities| -> Vec<(Kind, Capabilities)> {
            Kind::ALL
                .into_iter()
                .map(|kind| (kind, kind.wanted(bound)))
                .filter(|(_, caps)| !caps.is_empty())
                .collect()
        };
        assert_eq!(
            kinds(Pointer | PointerAbsolute | Keyboard | Button | Scroll | Text),
            [
                (Kind::Keyboard, Keyboard | Text),
                (Kind::Pointer, Pointer | Button | Scroll),
                (Kind::Absolute, PointerAbsolute | Button | Scroll),
            ]
        );
        assert_eq!(kinds(Pointer | Button), [(Kind::Pointer, Pointer | Button)]);
        assert_eq!(kinds(Scroll | Button), [(Kind::Wheel, Scroll | Button)]);
        assert_eq!(kinds(Text.into()), [(Kind::Keyboard, Text.into())]);
        assert_eq!(kinds(Capabilities::empty()), []);
    }

    #[test]
    fn the_seat_offers_what_was_granted() {
        use DeviceCapability::*;
        let config = |keyboard, pointer, regions| Config {
            keyboard,
            pointer,
            regions,
        };
        assert_eq!(
            config(true, true, layout()).capabilities(true),
            Keyboard | Text | Pointer | PointerAbsolute | Button | Scroll
        );
        assert_eq!(
            config(true, true, Vec::new()).capabilities(true),
            Keyboard | Text | Pointer | Button | Scroll,
            "no region, no absolute pointer"
        );
        assert_eq!(
            config(true, true, layout()).capabilities(false),
            Pointer | PointerAbsolute | Button | Scroll,
            "a keyboard needs a keymap"
        );
        assert_eq!(
            config(true, false, layout()).capabilities(true),
            Keyboard | Text
        );
        assert_eq!(
            config(false, false, layout()).capabilities(true),
            Capabilities::empty()
        );
    }

    // A real client over a socket pair

    /// A libei client: its events arrive on a thread of the test's.
    struct Client {
        context: ei::Context,
        events: mpsc::Receiver<EiEvent>,
        serial: reis::event::Connection,
    }

    impl Client {
        fn connect(fd: OwnedFd, context_type: ei::handshake::ContextType) -> Self {
            let (setup_tx, setup_rx) = mpsc::channel();
            let (tx, events) = mpsc::channel();
            // The events iterator cannot leave the thread that makes it.
            std::thread::spawn(move || {
                let context = ei::Context::new(UnixStream::from(fd)).expect("a socket");
                let (serial, iterator) = context
                    .handshake_blocking("test client", context_type)
                    .expect("the handshake works");
                let _ = setup_tx.send((context, serial));
                for event in iterator {
                    let Ok(event) = event else { break };
                    if tx.send(event).is_err() {
                        break;
                    }
                }
            });
            let (context, serial) = setup_rx.recv_timeout(WAIT).expect("the handshake finishes");
            Self {
                context,
                events,
                serial,
            }
        }

        fn next(&self) -> EiEvent {
            self.events
                .recv_timeout(WAIT)
                .expect("the server sends an event")
        }

        /// Binds everything the seat offers, and collects the devices that come with it
        /// until `count` of them are resumed.
        fn bind_all(&self, count: usize) -> Vec<reis::event::Device> {
            let EiEvent::SeatAdded(seat) = self.next() else {
                panic!("the first event is the seat");
            };
            assert_eq!(seat.seat.name(), Some("seat0"));
            seat.seat.bind_capabilities(
                Cap::Pointer
                    | Cap::PointerAbsolute
                    | Cap::Keyboard
                    | Cap::Button
                    | Cap::Scroll
                    | Cap::Text
                    | Cap::Touch,
            );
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

        /// Sends the events `emit` makes as one frame of `device`.
        fn frame(&self, device: &reis::event::Device, emit: impl FnOnce()) {
            let serial = self.serial.serial();
            device.device().start_emulating(serial, 1);
            emit();
            device.device().frame(serial, 1);
            self.context.flush().expect("flushed");
        }
    }

    fn device<'a>(devices: &'a [reis::event::Device], name: &str) -> &'a reis::event::Device {
        devices
            .iter()
            .find(|d| d.name() == Some(name))
            .unwrap_or_else(|| panic!("no {name} device in {devices:?}"))
    }

    fn start(
        config: Config,
        keymap: Option<Arc<Keymap>>,
    ) -> (Server, Arc<Recorder>, mpsc::Receiver<Call>, Client) {
        let (recorder, calls) = Recorder::new(keymap);
        let (server, fd) = Server::start(config, recorder.clone()).expect("the server starts");
        let client = Client::connect(fd, ei::handshake::ContextType::Sender);
        (server, recorder, calls, client)
    }

    fn all_granted() -> Config {
        Config {
            keyboard: true,
            pointer: true,
            regions: layout(),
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
    fn a_client_gets_the_granted_devices_with_the_keymap_and_regions() {
        let (_server, _recorder, _calls, client) = start(all_granted(), Some(keymap("xkb one")));
        let devices = client.bind_all(3);

        let keyboard = device(&devices, "keyboard");
        assert!(keyboard.has_capability(Cap::Keyboard));
        assert!(keyboard.has_capability(Cap::Text));
        assert!(!keyboard.has_capability(Cap::Pointer));
        let map = keyboard.keymap().expect("the keyboard carries the keymap");
        assert_eq!(map.size, 7);
        assert_eq!(keymap_text(map), "xkb one");

        let pointer = device(&devices, "pointer");
        for cap in [Cap::Pointer, Cap::Button, Cap::Scroll] {
            assert!(pointer.has_capability(cap), "{cap:?}");
        }
        assert!(!pointer.has_capability(Cap::PointerAbsolute));
        assert!(pointer.keymap().is_none());

        let absolute = device(&devices, "absolute pointer");
        for cap in [Cap::PointerAbsolute, Cap::Button, Cap::Scroll] {
            assert!(absolute.has_capability(cap), "{cap:?}");
        }
        let regions: Vec<_> = absolute
            .regions()
            .iter()
            .map(|r| (r.x, r.y, r.width, r.height, r.scale, r.mapping_id.clone()))
            .collect();
        assert_eq!(
            regions,
            [
                (0, 0, 1920, 1080, 1.0, Some("stream-0".to_string())),
                (1920, 0, 1280, 720, 1.0, Some("stream-1".to_string())),
            ]
        );
        assert!(
            devices
                .iter()
                .all(|d| d.device_type() == ei::device::DeviceType::Virtual)
        );
    }

    #[test]
    fn without_regions_or_a_keyboard_grant_those_devices_are_not_offered() {
        let config = Config {
            keyboard: false,
            pointer: true,
            regions: Vec::new(),
        };
        let (_server, _recorder, _calls, client) = start(config, Some(keymap("xkb")));
        let devices = client.bind_all(1);
        assert_eq!(devices[0].name(), Some("pointer"));
    }

    #[test]
    fn events_from_the_client_reach_the_sink_in_order() {
        let (_server, _recorder, calls, client) = start(all_granted(), Some(keymap("xkb")));
        let devices = client.bind_all(3);

        let keyboard = device(&devices, "keyboard");
        let keys = keyboard.interface::<ei::Keyboard>().expect("ei_keyboard");
        client.frame(keyboard, || {
            keys.key(30, ei::keyboard::KeyState::Press);
            keys.key(30, ei::keyboard::KeyState::Released);
        });
        let text = keyboard.interface::<ei::Text>().expect("ei_text");
        client.frame(keyboard, || {
            text.keysym(0x7a, ei::keyboard::KeyState::Press)
        });

        let absolute = device(&devices, "absolute pointer");
        let position = absolute
            .interface::<ei::PointerAbsolute>()
            .expect("absolute");
        let buttons = absolute.interface::<ei::Button>().expect("ei_button");
        client.frame(absolute, || {
            position.motion_absolute(2000.0, 100.0);
            buttons.button(272, ei::button::ButtonState::Press);
        });

        let pointer = device(&devices, "pointer");
        let relative = pointer.interface::<ei::Pointer>().expect("ei_pointer");
        let scroll = pointer.interface::<ei::Scroll>().expect("ei_scroll");
        client.frame(pointer, || {
            relative.motion_relative(3.0, -4.0);
            scroll.scroll_discrete(0, 240);
            scroll.scroll_stop(0, 1, 0);
        });

        let expected = [
            Call::Key(30, true),
            Call::Key(30, false),
            Call::Keysym(0x7a, true),
            Call::Absolute("DP-2".into(), 80.0, 100.0, 1280.0, 720.0),
            Call::Button(272, true),
            Call::Motion(3.0, -4.0),
            Call::Discrete(Axis::Vertical, 2),
            Call::ScrollStop(false, true),
        ];
        for call in expected {
            assert_eq!(calls.recv_timeout(WAIT), Ok(call));
        }
    }

    #[test]
    fn ending_the_session_disconnects_the_client_and_lifts_what_it_holds() {
        let (server, _recorder, calls, client) = start(all_granted(), Some(keymap("xkb")));
        let devices = client.bind_all(3);
        let keyboard = device(&devices, "keyboard");
        let keys = keyboard.interface::<ei::Keyboard>().expect("ei_keyboard");
        client.frame(keyboard, || keys.key(30, ei::keyboard::KeyState::Press));
        let pointer = device(&devices, "pointer");
        let buttons = pointer.interface::<ei::Button>().expect("ei_button");
        client.frame(pointer, || {
            buttons.button(272, ei::button::ButtonState::Press)
        });
        assert_eq!(calls.recv_timeout(WAIT), Ok(Call::Key(30, true)));
        assert_eq!(calls.recv_timeout(WAIT), Ok(Call::Button(272, true)));

        drop(server);

        let mut lifted = vec![calls.recv_timeout(WAIT), calls.recv_timeout(WAIT)];
        lifted.sort_by_key(|c| format!("{c:?}"));
        assert_eq!(
            lifted,
            [Ok(Call::Button(272, false)), Ok(Call::Key(30, false))]
        );
        let disconnected = loop {
            if let EiEvent::Disconnected(d) = client.next() {
                break d;
            }
        };
        assert_eq!(
            disconnected.reason,
            ei::connection::DisconnectReason::Disconnected
        );
    }

    #[test]
    fn a_client_that_leaves_has_its_keys_lifted() {
        let (_server, _recorder, calls, client) = start(all_granted(), Some(keymap("xkb")));
        let devices = client.bind_all(3);
        let keyboard = device(&devices, "keyboard");
        let keys = keyboard.interface::<ei::Keyboard>().expect("ei_keyboard");
        client.frame(keyboard, || keys.key(30, ei::keyboard::KeyState::Press));
        assert_eq!(calls.recv_timeout(WAIT), Ok(Call::Key(30, true)));

        client.serial.connection().disconnect();
        client.context.flush().expect("flushed");

        assert_eq!(calls.recv_timeout(WAIT), Ok(Call::Key(30, false)));
    }

    #[test]
    fn a_new_keymap_replaces_the_keyboard() {
        let (_server, recorder, calls, client) = start(all_granted(), Some(keymap("xkb one")));
        let devices = client.bind_all(3);
        let keyboard = device(&devices, "keyboard");
        let keys = keyboard.interface::<ei::Keyboard>().expect("ei_keyboard");
        client.frame(keyboard, || keys.key(30, ei::keyboard::KeyState::Press));
        assert_eq!(calls.recv_timeout(WAIT), Ok(Call::Key(30, true)));

        recorder.publish(keymap("xkb number two"));

        assert_eq!(calls.recv_timeout(WAIT), Ok(Call::Key(30, false)));
        let EiEvent::DeviceRemoved(removed) = client.next() else {
            panic!("the old keyboard goes first");
        };
        assert_eq!(&removed.device, keyboard);
        let EiEvent::DeviceAdded(added) = client.next() else {
            panic!("then the new one comes");
        };
        assert_eq!(added.device.name(), Some("keyboard"));
        let map = added.device.keymap().expect("with the new keymap");
        assert_eq!(keymap_text(map), "xkb number two");
        assert!(matches!(client.next(), EiEvent::DeviceResumed(_)));
    }

    #[test]
    fn a_receiver_context_is_refused() {
        let (recorder, _calls) = Recorder::new(Some(keymap("xkb")));
        let (_server, fd) = Server::start(all_granted(), recorder).expect("the server starts");
        let client = Client::connect(fd, ei::handshake::ContextType::Receiver);
        let EiEvent::Disconnected(d) = client.next() else {
            panic!("a receiver is sent away");
        };
        assert_eq!(d.reason, ei::connection::DisconnectReason::Mode);
    }
}
