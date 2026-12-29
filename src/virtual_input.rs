//! Synthetic keyboard and pointer input, injected through the compositor's virtual-input
//! protocols (`zwp_virtual_keyboard_v1`, `zwlr_virtual_pointer_v1`).
//!
//! An [`Injector`] is one Wayland client connection with its own thread, owning one virtual
//! keyboard and/or one virtual pointer. The portal makes one per remote-desktop session, so
//! closing the session (dropping the injector) releases every key and button the session
//! still holds and destroys the devices, and one session's held keys never leak into
//! another's.
//!
//! # Driving it
//!
//! Every method queues the event and returns at once; the events reach the compositor in
//! call order. [`Injector::connect`] and [`available`] block on Wayland round trips, so call
//! them from [`crate::bridge::unblock`]. The EIS server ([`crate::eis`]) drives the same
//! devices by translating libei events one to one:
//!
//! | libei / portal event            | call                                              |
//! |---------------------------------|---------------------------------------------------|
//! | keyboard key (evdev code)       | [`Injector::key`]                                 |
//! | keysym (portal only)            | [`Injector::keysym`]                              |
//! | relative pointer motion         | [`Injector::pointer_motion`]                      |
//! | absolute pointer motion         | [`Injector::pointer_motion_absolute`]             |
//! | button (evdev code)             | [`Injector::button`]                              |
//! | smooth scroll, with `stop`      | [`Injector::scroll`], [`Injector::scroll_stop`]   |
//! | wheel clicks (`v120` / 120)     | [`Injector::scroll_discrete`]                     |
//!
//! Absolute motion names the output by connector (`eDP-1`) and gives the position and the
//! size of the space it is in; the injector scales that onto the output, so the caller never
//! needs the compositor's coordinates. A connector the compositor has no `wl_output` named
//! for falls back to the whole desktop.
//!
//! The compositor's keymap is also available as a file descriptor ([`Keymap`]), for handing
//! to a client that has to interpret key codes the same way; [`Injector::watch_keymap`]
//! reports layout changes.
//!
//! # Keys and modifiers
//!
//! The virtual keyboard uses the compositor's own keymap, read from a `wl_keyboard` on the
//! seat and handed back unchanged, so evdev codes mean what they mean on the real keyboard.
//! A virtual keyboard has no state in the compositor: the injector tracks modifiers in an
//! xkb state and sends `modifiers` whenever they change. For [`Injector::keysym`] it finds
//! the key and shift level that produce the keysym in the keymap, holds the modifiers that
//! level needs (Shift, AltGr) around the key, and switches the layout group when only
//! another layout has it. A keysym the keymap cannot produce is dropped with a log line.

use std::{
    collections::HashMap,
    fmt,
    fs::File,
    os::{
        fd::{AsFd, BorrowedFd, OwnedFd},
        unix::fs::FileExt,
    },
    sync::{Arc, Mutex, mpsc},
    thread::JoinHandle,
    time::Instant,
};

use calloop::{
    EventLoop, LoopSignal,
    channel::{self, Channel, Event as ChannelEvent, Sender},
};
use calloop_wayland_source::WaylandSource;
use wayland_client::{
    Connection, Dispatch, EventQueue, Proxy, QueueHandle, WEnum, delegate_noop,
    globals::{GlobalList, GlobalListContents, registry_queue_init},
    protocol::{
        wl_keyboard::{self, WlKeyboard},
        wl_output::{self, WlOutput},
        wl_pointer,
        wl_registry::{self, WlRegistry},
        wl_seat::{self, Capability, WlSeat},
    },
};
use wayland_protocols_misc::zwp_virtual_keyboard_v1::client::{
    zwp_virtual_keyboard_manager_v1::ZwpVirtualKeyboardManagerV1,
    zwp_virtual_keyboard_v1::ZwpVirtualKeyboardV1,
};
use wayland_protocols_wlr::virtual_pointer::v1::client::{
    zwlr_virtual_pointer_manager_v1::ZwlrVirtualPointerManagerV1,
    zwlr_virtual_pointer_v1::ZwlrVirtualPointerV1,
};
use xkbcommon::xkb;

/// Which virtual devices to create.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Devices {
    pub keyboard: bool,
    pub pointer: bool,
}

/// Why an [`Injector`] could not be made.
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

/// The scroll axes, numbered as in `wl_pointer.axis` and the portal's discrete-axis argument.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Axis {
    Vertical,
    Horizontal,
}

impl Axis {
    fn to_wayland(self) -> wl_pointer::Axis {
        match self {
            Axis::Vertical => wl_pointer::Axis::VerticalScroll,
            Axis::Horizontal => wl_pointer::Axis::HorizontalScroll,
        }
    }
}

/// The compositor's keymap, as `wl_keyboard.keymap` delivers it: XKB text in a file.
pub struct Keymap {
    fd: OwnedFd,
    size: u32,
}

impl Keymap {
    /// A keymap of `size` bytes (the text and its NUL) behind `fd`.
    pub fn new(fd: OwnedFd, size: u32) -> Self {
        Self { fd, size }
    }

    pub fn fd(&self) -> BorrowedFd<'_> {
        self.fd.as_fd()
    }

    pub fn size(&self) -> u32 {
        self.size
    }

    /// Whether `other` holds the same text. Compositors send the keymap again without it
    /// having changed: wlroots does each time the seat switches keyboards, our virtual one
    /// included.
    pub fn same_text(&self, other: &Keymap) -> bool {
        self.size == other.size && matches!((self.text(), other.text()), (Ok(a), Ok(b)) if a == b)
    }

    /// The bytes of the file, read at an offset so that the descriptor can still be handed on.
    fn text(&self) -> std::io::Result<Vec<u8>> {
        let mut text = vec![0; self.size as usize];
        File::from(self.fd.try_clone()?).read_exact_at(&mut text, 0)?;
        Ok(text)
    }
}

/// Told about each new keymap; returns `false` once it is no longer interested.
pub type KeymapWatcher = Box<dyn FnMut(&Arc<Keymap>) -> bool + Send>;

/// The keymap in use, shared between the injector thread, which learns of changes, and the
/// callers that watch them.
#[derive(Default)]
struct Keymaps {
    current: Option<Arc<Keymap>>,
    watchers: Vec<KeymapWatcher>,
}

impl Keymaps {
    fn publish(&mut self, keymap: Arc<Keymap>) {
        self.watchers.retain_mut(|watcher| watcher(&keymap));
        self.current = Some(keymap);
    }
}

type SharedKeymaps = Arc<Mutex<Keymaps>>;

/// How far one wheel click scrolls, in the surface-local units of `wl_pointer.axis`; what
/// libinput and wlroots use for a notch.
const PIXELS_PER_CLICK: f64 = 15.0;

/// The resolution absolute positions are sent at: the protocol takes integers, so the
/// position is scaled onto an extent of this many steps, far finer than any display.
const ABSOLUTE_STEPS: u32 = 1 << 20;

/// An event for the injector thread.
enum Command {
    Key {
        code: u32,
        pressed: bool,
    },
    Keysym {
        keysym: u32,
        pressed: bool,
    },
    Motion {
        dx: f64,
        dy: f64,
    },
    Absolute {
        output: Option<String>,
        x: f64,
        y: f64,
        width: f64,
        height: f64,
    },
    Button {
        code: u32,
        pressed: bool,
    },
    Scroll {
        dx: f64,
        dy: f64,
        finish: bool,
    },
    ScrollStop {
        horizontal: bool,
        vertical: bool,
    },
    ScrollDiscrete {
        axis: Axis,
        steps: i32,
    },
}

/// A connection to the compositor with a virtual keyboard and/or pointer. Dropping it
/// releases what is held, destroys the devices and ends the thread.
pub struct Injector {
    commands: Option<Sender<Command>>,
    keymaps: SharedKeymaps,
    thread: Option<JoinHandle<()>>,
}

impl Injector {
    /// Connects and creates the devices asked for. Blocks until the compositor has answered
    /// (and, for a keyboard, sent its keymap), so run it off the bus executor.
    pub fn connect(devices: Devices) -> Result<Self, Error> {
        let (commands, channel) = channel::channel();
        let (ready_tx, ready_rx) = mpsc::channel();
        let keymaps = SharedKeymaps::default();
        let shared = keymaps.clone();
        let thread = std::thread::Builder::new()
            .name("virtual-input".into())
            .spawn(move || run(devices, channel, shared, ready_tx))
            .map_err(|e| error("cannot start the input thread", e))?;
        match ready_rx.recv() {
            Ok(Ok(())) => Ok(Self {
                commands: Some(commands),
                keymaps,
                thread: Some(thread),
            }),
            Ok(Err(e)) => Err(e),
            Err(_) => Err(Error("the input thread ended while starting".into())),
        }
    }

    fn send(&self, command: Command) {
        if let Some(commands) = &self.commands
            && commands.send(command).is_err()
        {
            log::debug!("the input thread is gone; dropping an event");
        }
    }

    /// An evdev key code (`KEY_A` = 30) goes down or up.
    pub fn key(&self, code: u32, pressed: bool) {
        self.send(Command::Key { code, pressed });
    }

    /// The key that types `keysym` goes down or up, with the modifiers it needs.
    pub fn keysym(&self, keysym: u32, pressed: bool) {
        self.send(Command::Keysym { keysym, pressed });
    }

    /// The pointer moves by (`dx`, `dy`) logical pixels.
    pub fn pointer_motion(&self, dx: f64, dy: f64) {
        self.send(Command::Motion { dx, dy });
    }

    /// The pointer goes to (`x`, `y`) in a space of `width` × `height` that covers the
    /// output `output` (a connector name), or the whole desktop when `None`.
    pub fn pointer_motion_absolute(
        &self,
        output: Option<&str>,
        x: f64,
        y: f64,
        width: f64,
        height: f64,
    ) {
        self.send(Command::Absolute {
            output: output.map(str::to_owned),
            x,
            y,
            width,
            height,
        });
    }

    /// An evdev button code (`BTN_LEFT` = 272) goes down or up.
    pub fn button(&self, code: u32, pressed: bool) {
        self.send(Command::Button { code, pressed });
    }

    /// Smooth scrolling by (`dx`, `dy`) pixels, positive towards the bottom and the right.
    /// `finish` ends a gesture (fingers lifted), so the compositor can start kinetic
    /// scrolling or stop it.
    pub fn scroll(&self, dx: f64, dy: f64, finish: bool) {
        self.send(Command::Scroll { dx, dy, finish });
    }

    /// Ends scrolling along the chosen axes without moving, so the compositor can start
    /// kinetic scrolling or stop it.
    pub fn scroll_stop(&self, horizontal: bool, vertical: bool) {
        self.send(Command::ScrollStop {
            horizontal,
            vertical,
        });
    }

    /// Wheel clicks along `axis`, positive towards the bottom and the right.
    pub fn scroll_discrete(&self, axis: Axis, steps: i32) {
        self.send(Command::ScrollDiscrete { axis, steps });
    }

    /// Has `watcher` called with every keymap the compositor sends from now on, on the input
    /// thread (so it must not block), until it returns `false`. The keymap in use now, if
    /// the injector has a keyboard, is returned instead of being passed to it, so the two
    /// cannot miss or repeat one.
    pub fn watch_keymap(
        &self,
        watcher: impl FnMut(&Arc<Keymap>) -> bool + Send + 'static,
    ) -> Option<Arc<Keymap>> {
        let mut keymaps = self.keymaps.lock().unwrap_or_else(|e| e.into_inner());
        keymaps.watchers.push(Box::new(watcher));
        keymaps.current.clone()
    }
}

impl Drop for Injector {
    fn drop(&mut self) {
        // Closing the channel is what tells the thread to release everything; waiting for it
        // means the keys are up before the session reports itself closed.
        self.commands = None;
        if let Some(thread) = self.thread.take()
            && thread.join().is_err()
        {
            log::warn!("the input thread panicked");
        }
    }
}

/// Which devices this compositor can offer. Connects once, and answers none when it cannot.
pub fn available() -> Devices {
    match probe() {
        Ok(devices) => devices,
        Err(e) => {
            log::warn!("cannot ask the compositor for virtual input: {e}");
            Devices::default()
        }
    }
}

fn probe() -> Result<Devices, Error> {
    let connection = Connection::connect_to_env().map_err(|e| error("cannot connect", e))?;
    let (globals, _queue) =
        registry_queue_init::<Wl>(&connection).map_err(|e| error("cannot list the globals", e))?;
    let has = |interface: &str| {
        globals
            .contents()
            .with_list(|list| list.iter().any(|g| g.interface == interface))
    };
    let seat = has("wl_seat");
    Ok(Devices {
        keyboard: seat && has("zwp_virtual_keyboard_manager_v1"),
        pointer: seat && has("zwlr_virtual_pointer_manager_v1"),
    })
}

// Modifiers and keys, without Wayland

/// What `zwp_virtual_keyboard_v1.modifiers` carries.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Mods {
    depressed: u32,
    latched: u32,
    locked: u32,
    group: u32,
}

/// What the virtual keyboard must be told, in order.
#[derive(Debug, PartialEq, Eq)]
enum Out {
    Key { code: u32, pressed: bool },
    Mods(Mods),
}

/// Where a keymap produces a keysym.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Place {
    /// Evdev code.
    code: u32,
    layout: u32,
    level: u32,
}

/// Modifiers and layout held on top of the real state while a keysym key is down.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Extra {
    mods: u32,
    group: u32,
}

struct HeldSym {
    keysym: u32,
    code: u32,
    extra: Option<Extra>,
}

/// The keyboard's key and modifier state under one keymap.
struct Keyboard {
    keymap: xkb::Keymap,
    /// What the keys pressed so far add up to.
    state: xkb::State,
    /// Scratch state for asking what a key makes under other modifiers.
    probe: xkb::State,
    /// Every keysym and where it can be typed, the current layout's places first.
    places: HashMap<u32, Vec<Place>>,
    /// Evdev codes that are down.
    held: Vec<u32>,
    held_syms: Vec<HeldSym>,
    /// What the compositor was last told.
    sent: Mods,
}

/// The offset between evdev codes and xkb keycodes.
const XKB_OFFSET: u32 = 8;

impl Keyboard {
    fn new(keymap: xkb::Keymap) -> Self {
        let state = xkb::State::new(&keymap);
        let probe = xkb::State::new(&keymap);
        let places = places(&keymap);
        Self {
            keymap,
            state,
            probe,
            places,
            held: Vec::new(),
            held_syms: Vec::new(),
            sent: Mods::default(),
        }
    }

    /// The layout the keys are read in when no keysym overrides it.
    fn group(&self) -> u32 {
        self.state.serialize_layout(xkb::STATE_LAYOUT_EFFECTIVE)
    }

    /// What the compositor should believe the modifiers are now.
    fn wanted(&self) -> Mods {
        // Only the newest keysym's: what an older one still held needed would change what the
        // newer one types.
        let extra = self.held_syms.last().and_then(|s| s.extra);
        Mods {
            depressed: self.state.serialize_mods(xkb::STATE_MODS_DEPRESSED)
                | extra.map_or(0, |e| e.mods),
            latched: self.state.serialize_mods(xkb::STATE_MODS_LATCHED),
            locked: self.state.serialize_mods(xkb::STATE_MODS_LOCKED),
            group: extra.map_or_else(|| self.group(), |e| e.group),
        }
    }

    fn sync(&mut self, out: &mut Vec<Out>) {
        let wanted = self.wanted();
        if wanted != self.sent {
            self.sent = wanted;
            out.push(Out::Mods(wanted));
        }
    }

    fn emit_key(&mut self, code: u32, pressed: bool, out: &mut Vec<Out>) {
        // A code xkb cannot address is no key of this keymap.
        let Some(xkb_code) = code.checked_add(XKB_OFFSET) else {
            return;
        };
        self.sync(out);
        out.push(Out::Key { code, pressed });
        if pressed {
            if !self.held.contains(&code) {
                self.held.push(code);
            }
        } else {
            self.held.retain(|&c| c != code);
        }
        let direction = if pressed {
            xkb::KeyDirection::Down
        } else {
            xkb::KeyDirection::Up
        };
        self.state
            .update_key(xkb::Keycode::new(xkb_code), direction);
        self.sync(out);
    }

    /// A key by evdev code.
    fn key(&mut self, code: u32, pressed: bool) -> Vec<Out> {
        let mut out = Vec::new();
        self.emit_key(code, pressed, &mut out);
        out
    }

    /// The place to type `keysym` from: in the current layout if it has it.
    fn place(&self, keysym: u32) -> Option<Place> {
        let places = self.places.get(&keysym)?;
        let group = self.group();
        places
            .iter()
            .find(|p| p.layout == group)
            .or(places.first())
            .copied()
    }

    /// What `place` needs on top of the current state: the smallest set of modifiers that
    /// makes its key produce its level, and its layout.
    fn extra_for(&mut self, place: Place) -> Option<Extra> {
        let depressed = self.state.serialize_mods(xkb::STATE_MODS_DEPRESSED);
        let latched = self.state.serialize_mods(xkb::STATE_MODS_LATCHED);
        let locked = self.state.serialize_mods(xkb::STATE_MODS_LOCKED);
        let key = xkb::Keycode::new(place.code + XKB_OFFSET);
        let mods = self.keymap.num_mods().min(8);
        let mut candidates: Vec<u32> = (0..1u32 << mods).collect();
        candidates.sort_by_key(|m| (m.count_ones(), *m));
        for extra in candidates {
            self.probe
                .update_mask(depressed | extra, latched, locked, place.layout, 0, 0);
            if self.probe.key_get_level(key, place.layout) == place.level {
                let extra = extra & !depressed;
                return (extra != 0 || place.layout != self.group()).then_some(Extra {
                    mods: extra,
                    group: place.layout,
                });
            }
        }
        None
    }

    /// A key by keysym; `None` when the keymap has no key for it.
    fn keysym(&mut self, keysym: u32, pressed: bool) -> Option<Vec<Out>> {
        let mut out = Vec::new();
        if pressed {
            if self.held_syms.iter().any(|s| s.keysym == keysym) {
                return Some(out);
            }
            let place = self.place(keysym)?;
            let extra = self.extra_for(place);
            self.held_syms.push(HeldSym {
                keysym,
                code: place.code,
                extra,
            });
            self.emit_key(place.code, true, &mut out);
        } else {
            let code = match self.held_syms.iter().position(|s| s.keysym == keysym) {
                Some(at) => self.held_syms[at].code,
                None => self.place(keysym)?.code,
            };
            self.emit_key(code, false, &mut out);
            self.held_syms.retain(|s| s.keysym != keysym);
            self.sync(&mut out);
        }
        Some(out)
    }

    /// Lifts everything that is down.
    fn release_all(&mut self) -> Vec<Out> {
        let mut out = Vec::new();
        for code in self.held.clone() {
            self.emit_key(code, false, &mut out);
        }
        self.held_syms.clear();
        self.sync(&mut out);
        out
    }
}

/// Every keysym the keymap can type, with the places that type it: by layout, then level,
/// then key.
fn places(keymap: &xkb::Keymap) -> HashMap<u32, Vec<Place>> {
    let mut places: HashMap<u32, Vec<Place>> = HashMap::new();
    for raw in keymap.min_keycode().raw()..=keymap.max_keycode().raw() {
        let Some(code) = raw.checked_sub(XKB_OFFSET) else {
            continue;
        };
        let key = xkb::Keycode::new(raw);
        for layout in 0..keymap.num_layouts_for_key(key) {
            for level in 0..keymap.num_levels_for_key(key, layout) {
                for sym in keymap.key_get_syms_by_level(key, layout, level) {
                    places.entry(sym.raw()).or_default().push(Place {
                        code,
                        layout,
                        level,
                    });
                }
            }
        }
    }
    for list in places.values_mut() {
        list.sort_by_key(|p| (p.layout, p.level, p.code));
        list.dedup();
    }
    places
}

// Pointer arithmetic

/// `x` of `extent` as a position on an axis of [`ABSOLUTE_STEPS`]; `None` for an empty extent.
fn scale_absolute(x: f64, extent: f64) -> Option<(u32, u32)> {
    (extent > 0.0 && extent.is_finite() && x.is_finite()).then(|| {
        let fraction = (x / extent).clamp(0.0, 1.0);
        (
            (fraction * f64::from(ABSOLUTE_STEPS)).round() as u32,
            ABSOLUTE_STEPS,
        )
    })
}

// The Wayland side

struct Output {
    global: u32,
    proxy: WlOutput,
    /// The connector, from `wl_output.name` (version 4).
    name: Option<String>,
}

struct KeyboardDevice {
    virtual_keyboard: ZwpVirtualKeyboardV1,
    /// The seat's keyboard, where the compositor announces its keymap.
    seat_keyboard: WlKeyboard,
    keys: Option<Keyboard>,
}

struct PointerDevice {
    manager: ZwlrVirtualPointerManagerV1,
    /// Moves, buttons and scrolling, and absolute motion with no output.
    desktop: ZwlrVirtualPointerV1,
    /// One pointer per output (by registry name), made when absolute motion first needs it:
    /// the output is fixed when a virtual pointer is created.
    per_output: HashMap<u32, ZwlrVirtualPointerV1>,
    pressed: Vec<u32>,
}

/// Everything the injector thread works on.
struct Wl {
    started: Instant,
    keymaps: SharedKeymaps,
    queue: QueueHandle<Wl>,
    seat: Option<WlSeat>,
    seat_has_keyboard: bool,
    outputs: Vec<Output>,
    context: xkb::Context,
    keyboard: Option<KeyboardDevice>,
    pointer: Option<PointerDevice>,
    stop: Option<LoopSignal>,
}

impl Wl {
    fn new(queue: QueueHandle<Wl>, keymaps: SharedKeymaps) -> Self {
        Self {
            started: Instant::now(),
            keymaps,
            queue,
            seat: None,
            seat_has_keyboard: false,
            outputs: Vec::new(),
            context: xkb::Context::new(xkb::CONTEXT_NO_FLAGS),
            keyboard: None,
            pointer: None,
            stop: None,
        }
    }

    fn now(&self) -> u32 {
        self.started.elapsed().as_millis() as u32
    }

    fn bind_output(&mut self, registry: &WlRegistry, global: u32, version: u32) {
        // Connector names arrived with version 4.
        let proxy = registry.bind(global, version.min(4), &self.queue, global);
        self.outputs.push(Output {
            global,
            proxy,
            name: None,
        });
    }

    /// Loads the compositor's keymap and gives it to the virtual keyboard, replacing the
    /// previous one (a layout change). The keymap in use, sent again, changes nothing: what
    /// is held stays held.
    fn set_keymap(&mut self, fd: OwnedFd, size: u32) {
        let Some(device) = &mut self.keyboard else {
            return;
        };
        let keymap = Keymap::new(fd, size);
        let current = self
            .keymaps
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .current
            .clone();
        if current.is_some_and(|current| current.same_text(&keymap)) {
            return;
        }
        let compiled = match read_keymap(&self.context, &keymap) {
            Ok(compiled) => compiled,
            Err(e) => {
                log::warn!("cannot use the compositor's keymap: {e}");
                return;
            }
        };
        if let Some(old) = &mut device.keys {
            let out = old.release_all();
            send(&device.virtual_keyboard, self.started, out);
        }
        // XKB_V1 text, the only format `wl_keyboard` has.
        device
            .virtual_keyboard
            .keymap(wl_keyboard::KeymapFormat::XkbV1 as u32, keymap.fd(), size);
        device.keys = Some(Keyboard::new(compiled));
        self.keymaps
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .publish(Arc::new(keymap));
    }

    fn apply(&mut self, command: Command) {
        match command {
            Command::Key { code, pressed } => {
                if let Some(device) = &mut self.keyboard
                    && let Some(keys) = &mut device.keys
                {
                    let out = keys.key(code, pressed);
                    send(&device.virtual_keyboard, self.started, out);
                }
            }
            Command::Keysym { keysym, pressed } => {
                if let Some(device) = &mut self.keyboard
                    && let Some(keys) = &mut device.keys
                {
                    match keys.keysym(keysym, pressed) {
                        Some(out) => send(&device.virtual_keyboard, self.started, out),
                        None => log::warn!("the keymap has no key for keysym {keysym:#x}"),
                    }
                }
            }
            Command::Motion { dx, dy } => {
                let time = self.now();
                if let Some(pointer) = &self.pointer {
                    pointer.desktop.motion(time, dx, dy);
                    pointer.desktop.frame();
                }
            }
            Command::Absolute {
                output,
                x,
                y,
                width,
                height,
            } => self.absolute(output.as_deref(), x, y, width, height),
            Command::Button { code, pressed } => {
                let time = self.now();
                if let Some(pointer) = &mut self.pointer {
                    pointer.button(time, code, pressed);
                }
            }
            Command::Scroll { dx, dy, finish } => {
                let time = self.now();
                if let Some(pointer) = &self.pointer {
                    let p = &pointer.desktop;
                    p.axis_source(wl_pointer::AxisSource::Finger);
                    if dx != 0.0 {
                        p.axis(time, wl_pointer::Axis::HorizontalScroll, dx);
                    }
                    if dy != 0.0 {
                        p.axis(time, wl_pointer::Axis::VerticalScroll, dy);
                    }
                    if finish {
                        p.axis_stop(time, wl_pointer::Axis::HorizontalScroll);
                        p.axis_stop(time, wl_pointer::Axis::VerticalScroll);
                    }
                    p.frame();
                }
            }
            Command::ScrollStop {
                horizontal,
                vertical,
            } => {
                let time = self.now();
                if let Some(pointer) = &self.pointer {
                    let p = &pointer.desktop;
                    p.axis_source(wl_pointer::AxisSource::Finger);
                    if horizontal {
                        p.axis_stop(time, wl_pointer::Axis::HorizontalScroll);
                    }
                    if vertical {
                        p.axis_stop(time, wl_pointer::Axis::VerticalScroll);
                    }
                    p.frame();
                }
            }
            Command::ScrollDiscrete { axis, steps } => {
                let time = self.now();
                if let Some(pointer) = &self.pointer {
                    let p = &pointer.desktop;
                    p.axis_source(wl_pointer::AxisSource::Wheel);
                    p.axis_discrete(
                        time,
                        axis.to_wayland(),
                        f64::from(steps) * PIXELS_PER_CLICK,
                        steps,
                    );
                    p.frame();
                }
            }
        }
    }

    fn absolute(&mut self, output: Option<&str>, x: f64, y: f64, width: f64, height: f64) {
        let (Some((x, x_extent)), Some((y, y_extent))) =
            (scale_absolute(x, width), scale_absolute(y, height))
        else {
            log::warn!("absolute motion in an empty space ({width} × {height})");
            return;
        };
        let time = self.now();
        let global = output.and_then(|name| {
            let found = self
                .outputs
                .iter()
                .find(|o| o.name.as_deref() == Some(name))
                .map(|o| o.global);
            if found.is_none() {
                log::debug!("no wl_output named {name}: moving over the whole desktop");
            }
            found
        });
        let Some(device) = &mut self.pointer else {
            return;
        };
        let pointer = match global {
            Some(global) => {
                if !device.per_output.contains_key(&global) {
                    let (Some(seat), Some(output)) =
                        (&self.seat, self.outputs.iter().find(|o| o.global == global))
                    else {
                        return;
                    };
                    let created = device.manager.create_virtual_pointer_with_output(
                        Some(seat),
                        Some(&output.proxy),
                        &self.queue,
                        (),
                    );
                    device.per_output.insert(global, created);
                }
                &device.per_output[&global]
            }
            None => &device.desktop,
        };
        pointer.motion_absolute(time, x, y, x_extent, y_extent);
        pointer.frame();
    }

    /// Releases whatever is held and destroys the devices.
    fn shutdown(&mut self) {
        let time = self.now();
        if let Some(device) = self.keyboard.take() {
            if let Some(mut keys) = device.keys {
                send(&device.virtual_keyboard, self.started, keys.release_all());
            }
            device.virtual_keyboard.destroy();
            if device.seat_keyboard.version() >= 3 {
                device.seat_keyboard.release();
            }
        }
        if let Some(mut device) = self.pointer.take() {
            for code in std::mem::take(&mut device.pressed) {
                device
                    .desktop
                    .button(time, code, wl_pointer::ButtonState::Released);
                device.desktop.frame();
            }
            for pointer in device.per_output.into_values() {
                pointer.destroy();
            }
            device.desktop.destroy();
            device.manager.destroy();
        }
    }
}

impl PointerDevice {
    fn button(&mut self, time: u32, code: u32, pressed: bool) {
        let state = if pressed {
            if !self.pressed.contains(&code) {
                self.pressed.push(code);
            }
            wl_pointer::ButtonState::Pressed
        } else {
            self.pressed.retain(|&c| c != code);
            wl_pointer::ButtonState::Released
        };
        self.desktop.button(time, code, state);
        self.desktop.frame();
    }
}

/// Sends what a [`Keyboard`] produced.
fn send(keyboard: &ZwpVirtualKeyboardV1, started: Instant, out: Vec<Out>) {
    let time = started.elapsed().as_millis() as u32;
    for item in out {
        match item {
            Out::Key { code, pressed } => keyboard.key(time, code, u32::from(pressed)),
            Out::Mods(m) => keyboard.modifiers(m.depressed, m.latched, m.locked, m.group),
        }
    }
}

/// Compiles the text of `keymap`, which is NUL-terminated.
fn read_keymap(context: &xkb::Context, keymap: &Keymap) -> Result<xkb::Keymap, Error> {
    let mut text = keymap
        .text()
        .map_err(|e| error("cannot read the keymap", e))?;
    while text.last() == Some(&0) {
        text.pop();
    }
    let text = String::from_utf8(text).map_err(|e| error("the keymap is not text", e))?;
    xkb::Keymap::new_from_string(context, text, xkb::KEYMAP_FORMAT_TEXT_V1, 0)
        .ok_or_else(|| Error("the keymap does not compile".into()))
}

fn run(
    devices: Devices,
    commands: Channel<Command>,
    keymaps: SharedKeymaps,
    ready: mpsc::Sender<Result<(), Error>>,
) {
    let mut event_loop = match EventLoop::<Wl>::try_new() {
        Ok(event_loop) => event_loop,
        Err(e) => {
            let _ = ready.send(Err(error("cannot start the event loop", e)));
            return;
        }
    };
    let (mut wl, queue, connection) = match connect(devices, keymaps) {
        Ok(connected) => connected,
        Err(e) => {
            let _ = ready.send(Err(e));
            return;
        }
    };
    let handle = event_loop.handle();
    wl.stop = Some(event_loop.get_signal());
    let inserted = WaylandSource::new(connection.clone(), queue)
        .insert(handle.clone())
        .map(|_| ())
        .map_err(|e| error("cannot watch the Wayland connection", e))
        .and_then(|()| {
            handle
                .insert_source(commands, |event, _, wl| match event {
                    ChannelEvent::Msg(command) => wl.apply(command),
                    ChannelEvent::Closed => {
                        wl.shutdown();
                        if let Some(stop) = &wl.stop {
                            stop.stop();
                        }
                    }
                })
                .map(|_| ())
                .map_err(|e| error("cannot watch the command channel", e))
        });
    if let Err(e) = inserted {
        let _ = ready.send(Err(e));
        return;
    }
    let _ = ready.send(Ok(()));
    if let Err(e) = event_loop.run(None, &mut wl, |_| {}) {
        log::warn!("the input thread's event loop failed: {e}");
    }
    if let Err(e) = connection.flush() {
        log::debug!("cannot flush the last input events: {e}");
    }
}

/// Connects, binds what `devices` needs and waits until it works.
fn connect(
    devices: Devices,
    keymaps: SharedKeymaps,
) -> Result<(Wl, EventQueue<Wl>, Connection), Error> {
    let connection = Connection::connect_to_env().map_err(|e| error("cannot connect", e))?;
    let (globals, mut queue) =
        registry_queue_init::<Wl>(&connection).map_err(|e| error("cannot list the globals", e))?;
    let qh = queue.handle();
    let mut wl = Wl::new(qh.clone(), keymaps);
    let roundtrip = |queue: &mut EventQueue<Wl>, wl: &mut Wl| {
        queue
            .roundtrip(wl)
            .map(|_| ())
            .map_err(|e| error("the compositor stopped answering", e))
    };

    let seat: WlSeat = globals
        .bind(&qh, 1..=5, ())
        .map_err(|e| error("no wl_seat", e))?;
    wl.seat = Some(seat.clone());
    bind_outputs(&globals, &mut wl);
    // Capabilities and connector names.
    roundtrip(&mut queue, &mut wl)?;

    if devices.keyboard {
        wl.keyboard = Some(keyboard_device(&globals, &seat, &qh, wl.seat_has_keyboard)?);
        // The keymap arrives as the seat keyboard appears.
        roundtrip(&mut queue, &mut wl)?;
        if wl.keyboard.as_ref().is_none_or(|d| d.keys.is_none()) {
            return Err(Error("the compositor sent no usable keymap".into()));
        }
    }
    if devices.pointer {
        let manager: ZwlrVirtualPointerManagerV1 = globals
            .bind(&qh, 1..=2, ())
            .map_err(|e| error("no zwlr_virtual_pointer_manager_v1", e))?;
        let desktop = manager.create_virtual_pointer(Some(&seat), &qh, ());
        wl.pointer = Some(PointerDevice {
            manager,
            desktop,
            per_output: HashMap::new(),
            pressed: Vec::new(),
        });
        roundtrip(&mut queue, &mut wl)?;
    }
    Ok((wl, queue, connection))
}

fn bind_outputs(globals: &GlobalList, wl: &mut Wl) {
    let found: Vec<(u32, u32)> = globals.contents().with_list(|list| {
        list.iter()
            .filter(|g| g.interface == WlOutput::interface().name)
            .map(|g| (g.name, g.version))
            .collect()
    });
    for (name, version) in found {
        wl.bind_output(globals.registry(), name, version);
    }
}

fn keyboard_device(
    globals: &GlobalList,
    seat: &WlSeat,
    qh: &QueueHandle<Wl>,
    seat_has_keyboard: bool,
) -> Result<KeyboardDevice, Error> {
    if !seat_has_keyboard {
        return Err(Error(
            "the seat has no keyboard to take the keymap from".into(),
        ));
    }
    let manager: ZwpVirtualKeyboardManagerV1 = globals
        .bind(qh, 1..=1, ())
        .map_err(|e| error("no zwp_virtual_keyboard_manager_v1", e))?;
    Ok(KeyboardDevice {
        virtual_keyboard: manager.create_virtual_keyboard(seat, qh, ()),
        seat_keyboard: seat.get_keyboard(qh, ()),
        keys: None,
    })
}

impl Dispatch<WlRegistry, GlobalListContents> for Wl {
    fn event(
        wl: &mut Self,
        registry: &WlRegistry,
        event: wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wl_registry::Event::Global {
                name,
                interface,
                version,
            } if interface == WlOutput::interface().name => {
                wl.bind_output(registry, name, version);
            }
            wl_registry::Event::GlobalRemove { name } => {
                wl.outputs.retain(|o| o.global != name);
                if let Some(pointer) = wl.pointer.as_mut()
                    && let Some(gone) = pointer.per_output.remove(&name)
                {
                    gone.destroy();
                }
            }
            _ => {}
        }
    }
}

impl Dispatch<WlSeat, ()> for Wl {
    fn event(
        wl: &mut Self,
        _: &WlSeat,
        event: wl_seat::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_seat::Event::Capabilities {
            capabilities: WEnum::Value(capabilities),
        } = event
        {
            wl.seat_has_keyboard = capabilities.contains(Capability::Keyboard);
        }
    }
}

impl Dispatch<WlKeyboard, ()> for Wl {
    fn event(
        wl: &mut Self,
        _: &WlKeyboard,
        event: wl_keyboard::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_keyboard::Event::Keymap { format, fd, size } = event {
            if format == WEnum::Value(wl_keyboard::KeymapFormat::XkbV1) {
                wl.set_keymap(fd, size);
            } else {
                log::warn!("the compositor's keymap is not XKB text");
            }
        }
    }
}

impl Dispatch<WlOutput, u32> for Wl {
    fn event(
        wl: &mut Self,
        _: &WlOutput,
        event: wl_output::Event,
        global: &u32,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_output::Event::Name { name } = event
            && let Some(output) = wl.outputs.iter_mut().find(|o| o.global == *global)
        {
            output.name = Some(name);
        }
    }
}

delegate_noop!(Wl: ignore ZwpVirtualKeyboardManagerV1);
delegate_noop!(Wl: ignore ZwpVirtualKeyboardV1);
delegate_noop!(Wl: ignore ZwlrVirtualPointerManagerV1);
delegate_noop!(Wl: ignore ZwlrVirtualPointerV1);

#[cfg(test)]
mod tests {
    use super::*;

    /// A keymap that needs no xkeyboard-config: letters on two levels, digits on four, AltGr,
    /// Caps Lock, and a second layout that swaps `z` and `y`.
    const KEYMAP: &str = r#"
xkb_keymap {
  xkb_keycodes "t" {
    minimum = 8; maximum = 255;
    <AE01> = 10; <AD01> = 24; <AC01> = 38; <AB01> = 52; <AB02> = 53;
    <LCTL> = 37; <LFSH> = 50; <CAPS> = 66; <RALT> = 108; <SPCE> = 65;
  };
  xkb_types "t" {
    virtual_modifiers NumLock;
    type "ONE_LEVEL" { modifiers = none; map[none] = Level1; };
    type "ALPHABETIC" {
      modifiers = Shift+Lock;
      map[Shift] = Level2; map[Lock] = Level2;
    };
    type "FOUR_LEVEL" {
      modifiers = Shift+Mod5;
      map[Shift] = Level2; map[Mod5] = Level3; map[Shift+Mod5] = Level4;
    };
  };
  xkb_compat "t" {
    interpret Shift_L { action = SetMods(modifiers = Shift); };
    interpret Control_L { action = SetMods(modifiers = Control); };
    interpret ISO_Level3_Shift { action = SetMods(modifiers = Mod5); };
    interpret Caps_Lock { action = LockMods(modifiers = Lock); };
  };
  xkb_symbols "t" {
    key <LFSH> { [ Shift_L ] };
    key <LCTL> { [ Control_L ] };
    key <RALT> { [ ISO_Level3_Shift ] };
    key <CAPS> { [ Caps_Lock ] };
    key <SPCE> { [ space ] };
    key <AC01> { type = "ALPHABETIC", [ a, A ] };
    key <AD01> { type = "ALPHABETIC", [ q, Q ] };
    key <AE01> { type = "FOUR_LEVEL", [ 1, exclam, onesuperior, exclamdown ] };
    key <AB01> {
      type[Group1] = "ALPHABETIC", symbols[Group1] = [ z, Z ],
      type[Group2] = "ALPHABETIC", symbols[Group2] = [ y, Y ]
    };
    key <AB02> {
      type[Group1] = "ALPHABETIC", symbols[Group1] = [ x, X ],
      type[Group2] = "ALPHABETIC", symbols[Group2] = [ odiaeresis, Odiaeresis ]
    };
    modifier_map Shift { <LFSH> };
    modifier_map Control { <LCTL> };
    modifier_map Lock { <CAPS> };
    modifier_map Mod5 { <RALT> };
  };
};
"#;

    const SHIFT: u32 = 1;
    const CTRL: u32 = 1 << 2;
    const LOCK: u32 = 1 << 1;
    const MOD5: u32 = 1 << 7;

    const KEY_1: u32 = 2;
    const KEY_A: u32 = 30;
    const KEY_LEFTSHIFT: u32 = 42;
    const KEY_LEFTCTRL: u32 = 29;
    const KEY_RIGHTALT: u32 = 100;
    const KEY_CAPSLOCK: u32 = 58;
    const KEY_Q: u32 = 16;
    const KEY_Z: u32 = 44;

    fn keyboard() -> Keyboard {
        let context = xkb::Context::new(xkb::CONTEXT_NO_FLAGS);
        let keymap = xkb::Keymap::new_from_string(
            &context,
            KEYMAP.to_owned(),
            xkb::KEYMAP_FORMAT_TEXT_V1,
            0,
        )
        .expect("the test keymap compiles");
        Keyboard::new(keymap)
    }

    fn sym(name: &str) -> u32 {
        xkb::keysym_from_name(name, xkb::KEYSYM_NO_FLAGS).raw()
    }

    fn mods(depressed: u32, group: u32) -> Out {
        Out::Mods(Mods {
            depressed,
            group,
            ..Mods::default()
        })
    }

    fn locked(locked: u32) -> Out {
        Out::Mods(Mods {
            locked,
            ..Mods::default()
        })
    }

    fn key(code: u32, pressed: bool) -> Out {
        Out::Key { code, pressed }
    }

    #[test]
    fn a_plain_keysym_is_just_its_key() {
        let mut k = keyboard();
        assert_eq!(k.keysym(sym("a"), true), Some(vec![key(KEY_A, true)]));
        assert_eq!(k.keysym(sym("a"), false), Some(vec![key(KEY_A, false)]));
    }

    #[test]
    fn an_upper_case_keysym_holds_shift_around_its_key() {
        let mut k = keyboard();
        assert_eq!(
            k.keysym(sym("A"), true),
            Some(vec![mods(SHIFT, 0), key(KEY_A, true)])
        );
        assert_eq!(
            k.keysym(sym("A"), false),
            Some(vec![key(KEY_A, false), mods(0, 0)])
        );
    }

    #[test]
    fn the_third_level_holds_altgr_and_the_fourth_both() {
        let mut k = keyboard();
        assert_eq!(
            k.keysym(sym("onesuperior"), true),
            Some(vec![mods(MOD5, 0), key(KEY_1, true)])
        );
        k.keysym(sym("onesuperior"), false);
        assert_eq!(
            k.keysym(sym("exclamdown"), true),
            Some(vec![mods(SHIFT | MOD5, 0), key(KEY_1, true)])
        );
    }

    #[test]
    fn a_shift_the_remote_already_holds_is_not_added_twice() {
        let mut k = keyboard();
        k.keysym(sym("Shift_L"), true);
        assert_eq!(k.sent.depressed, SHIFT);
        assert_eq!(k.keysym(sym("A"), true), Some(vec![key(KEY_A, true)]));
        // Letting go of the letter leaves the held Shift alone.
        assert_eq!(k.keysym(sym("A"), false), Some(vec![key(KEY_A, false)]));
        assert_eq!(k.sent.depressed, SHIFT);
    }

    #[test]
    fn a_keysym_only_another_layout_has_switches_the_group_for_its_key() {
        let mut k = keyboard();
        // `y` sits on the Z key of the second layout.
        assert_eq!(
            k.keysym(sym("y"), true),
            Some(vec![mods(0, 1), key(KEY_Z, true)])
        );
        assert_eq!(
            k.keysym(sym("y"), false),
            Some(vec![key(KEY_Z, false), mods(0, 0)])
        );
    }

    #[test]
    fn the_current_layout_wins_when_both_have_the_keysym() {
        let mut k = keyboard();
        assert_eq!(k.place(sym("z")).map(|p| p.layout), Some(0));
        k.state.update_mask(0, 0, 0, 1, 0, 0);
        // `x` is only in the first layout and `odiaeresis` only in the second.
        assert_eq!(k.place(sym("odiaeresis")).map(|p| p.layout), Some(1));
        assert_eq!(k.place(sym("x")).map(|p| p.layout), Some(0));
    }

    #[test]
    fn a_keysym_the_keymap_lacks_is_refused() {
        let mut k = keyboard();
        assert_eq!(k.keysym(sym("Greek_alpha"), true), None);
        assert!(k.held.is_empty());
    }

    #[test]
    fn modifier_keys_by_code_move_the_modifier_state() {
        let mut k = keyboard();
        assert_eq!(
            k.key(KEY_LEFTCTRL, true),
            vec![key(KEY_LEFTCTRL, true), mods(CTRL, 0)]
        );
        assert_eq!(
            k.key(KEY_LEFTCTRL, false),
            vec![key(KEY_LEFTCTRL, false), mods(0, 0)]
        );
    }

    #[test]
    fn caps_lock_by_code_stays_locked_until_pressed_again() {
        let mut k = keyboard();
        let pressed = k.key(KEY_CAPSLOCK, true);
        // The key is a modifier while held, and the lock outlasts it.
        assert_eq!(
            pressed,
            vec![
                key(KEY_CAPSLOCK, true),
                Out::Mods(Mods {
                    depressed: LOCK,
                    locked: LOCK,
                    ..Mods::default()
                })
            ]
        );
        assert_eq!(
            k.key(KEY_CAPSLOCK, false),
            vec![key(KEY_CAPSLOCK, false), locked(LOCK)]
        );
        // A letter typed by keysym now needs no Shift, and the lock goes on being sent.
        assert_eq!(k.keysym(sym("A"), true), Some(vec![key(KEY_A, true)]));
        assert_eq!(k.sent.locked, LOCK);
    }

    #[test]
    fn only_the_newest_keysyms_modifiers_apply() {
        let mut k = keyboard();
        k.keysym(sym("A"), true);
        // Typed before `A` is let go: no Shift for it.
        assert_eq!(
            k.keysym(sym("q"), true),
            Some(vec![mods(0, 0), key(KEY_Q, true)])
        );
        assert_eq!(
            k.keysym(sym("q"), false),
            Some(vec![key(KEY_Q, false), mods(SHIFT, 0)])
        );
    }

    #[test]
    fn a_keymap_sent_again_is_the_same_keymap() {
        let keymap = |text: &str| {
            let fd =
                nix::sys::memfd::memfd_create(c"test-keymap", nix::sys::memfd::MFdFlags::empty())
                    .expect("memfd works");
            File::from(fd.try_clone().expect("a duplicate"))
                .write_all_at(text.as_bytes(), 0)
                .expect("the keymap is written");
            Keymap::new(fd, text.len() as u32)
        };
        let first = keymap("xkb one");
        assert!(first.same_text(&keymap("xkb one")));
        assert!(!first.same_text(&keymap("xkb two")));
        assert!(!first.same_text(&keymap("xkb one and more")));
    }

    #[test]
    fn releasing_all_lifts_keys_and_modifiers() {
        let mut k = keyboard();
        k.key(KEY_LEFTSHIFT, true);
        k.key(KEY_RIGHTALT, true);
        k.keysym(sym("a"), true);
        let out = k.release_all();
        let released: Vec<_> = out
            .iter()
            .filter_map(|o| match o {
                Out::Key {
                    code,
                    pressed: false,
                } => Some(*code),
                _ => None,
            })
            .collect();
        assert_eq!(released.len(), 3);
        assert!(k.held.is_empty());
        assert_eq!(k.sent, Mods::default());
        assert_eq!(out.last(), Some(&mods(0, 0)));
    }

    #[test]
    fn absolute_positions_scale_onto_the_steps() {
        assert_eq!(scale_absolute(0.0, 1920.0), Some((0, ABSOLUTE_STEPS)));
        assert_eq!(
            scale_absolute(960.0, 1920.0),
            Some((ABSOLUTE_STEPS / 2, ABSOLUTE_STEPS))
        );
        assert_eq!(
            scale_absolute(5000.0, 1920.0),
            Some((ABSOLUTE_STEPS, ABSOLUTE_STEPS))
        );
        assert_eq!(scale_absolute(-3.0, 1920.0), Some((0, ABSOLUTE_STEPS)));
        assert_eq!(scale_absolute(10.0, 0.0), None);
        assert_eq!(scale_absolute(f64::NAN, 100.0), None);
    }
}
