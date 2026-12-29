//! The Wayland side of input capture: one connection with its own thread that puts a thin
//! surface along each barrier, notices the pointer crossing it, and while a capture lasts
//! holds the pointer and the keyboard and forwards their input to the EIS server.
//!
//! # Barriers
//!
//! Each [`Strip`] becomes a `zwlr_layer_shell_v1` surface on the overlay layer of its output,
//! one pixel thick, anchored to the edge segment the barrier covers, with an exclusive zone of
//! -1 (so panels do not move it) and a transparent buffer. Its input region is the whole
//! surface, so the pointer enters it when it reaches the edge: that `wl_pointer.enter` is the
//! barrier being crossed. The surfaces exist only while the session is enabled; a click
//! on the outermost pixel of a screen edge goes to them meanwhile, not to the window below.
//!
//! # A capture
//!
//! On the crossing the pointer is locked on the strip (`zwp_pointer_constraints_v1`) and its
//! cursor hidden, so it stays at the edge while `zwp_relative_pointer_v1` reports how far the
//! user moves it. The strip's surface takes exclusive keyboard interactivity, and a
//! `zwp_keyboard_shortcuts_inhibitor_v1` on it asks the compositor to leave its own key binds
//! alone (where the compositor has no such protocol, its binds still fire). Motion, buttons,
//! scrolling, keys and modifiers go to the [`Feed`] of the EIS server, with the compositor's
//! keymap. When the app releases, the lock is dropped with a hint for where the cursor
//! should reappear, and the keyboard goes back.
//!
//! Compositors are free to ignore that hint, and sway does for anything but a window, which
//! would leave the cursor at the edge it was captured at, hidden for as long as it is over the
//! strip. So once the compositor has processed the unlock (a `wl_display.sync` tells), the
//! thread also moves the pointer to the hint with a virtual pointer, where the compositor
//! has the protocol for one. Moving it twice to the same place does no harm.
//!
//! What the session means by all this is [`Machine`]'s; this module does what it answers.

use std::{
    os::fd::{AsFd, OwnedFd},
    sync::Arc,
    time::{Duration, Instant},
};

use calloop::{
    EventLoop, LoopSignal,
    channel::{self, Channel, Event as ChannelEvent, Sender},
};
use calloop_wayland_source::WaylandSource;
use futures::channel::mpsc::UnboundedSender;
use nix::sys::memfd::{MFdFlags, memfd_create};
use wayland_client::{
    Connection, Dispatch, EventQueue, Proxy, QueueHandle, WEnum, delegate_noop,
    globals::{GlobalList, GlobalListContents, registry_queue_init},
    protocol::{
        wl_buffer::WlBuffer,
        wl_callback::{self, WlCallback},
        wl_compositor::WlCompositor,
        wl_display::WlDisplay,
        wl_keyboard::{self, WlKeyboard},
        wl_output::{self, WlOutput},
        wl_pointer::{self, WlPointer},
        wl_region::WlRegion,
        wl_registry::{self, WlRegistry},
        wl_seat::{self, Capability, WlSeat},
        wl_shm::{self, WlShm},
        wl_shm_pool::WlShmPool,
        wl_surface::WlSurface,
    },
};
use wayland_protocols::{
    wp::{
        keyboard_shortcuts_inhibit::zv1::client::{
            zwp_keyboard_shortcuts_inhibit_manager_v1::ZwpKeyboardShortcutsInhibitManagerV1,
            zwp_keyboard_shortcuts_inhibitor_v1::{self, ZwpKeyboardShortcutsInhibitorV1},
        },
        pointer_constraints::zv1::client::{
            zwp_locked_pointer_v1::{self, ZwpLockedPointerV1},
            zwp_pointer_constraints_v1::{Lifetime, ZwpPointerConstraintsV1},
        },
        relative_pointer::zv1::client::{
            zwp_relative_pointer_manager_v1::ZwpRelativePointerManagerV1,
            zwp_relative_pointer_v1::{self, ZwpRelativePointerV1},
        },
    },
    xdg::xdg_output::zv1::client::{
        zxdg_output_manager_v1::ZxdgOutputManagerV1,
        zxdg_output_v1::{self, ZxdgOutputV1},
    },
};
use wayland_protocols_wlr::layer_shell::v1::client::{
    zwlr_layer_shell_v1::{Layer, ZwlrLayerShellV1},
    zwlr_layer_surface_v1::{self, Anchor, KeyboardInteractivity, ZwlrLayerSurfaceV1},
};

use super::{
    Error, Event, SharedKeymap,
    eis::{Config, Feed, Input},
    geometry::{Bounds, Edge, Strip},
    machine::{Effect, Machine},
};
use crate::virtual_input::{Devices, Injector, Keymap};

/// The layer-shell namespace of the strips, for compositor rules.
const NAMESPACE: &str = "xdg-desktop-portal-gpui-input-capture";

/// What a wheel click is worth in `v120` units, for compositors that only send discrete steps.
const CLICK: i32 = 120;

/// A request for the thread.
pub(super) enum Command {
    /// The barriers the session has now, placed on zones that fill `bounds`; the session is
    /// suspended.
    Barriers {
        strips: Vec<Strip>,
        bounds: Option<Bounds>,
    },
    Enable,
    Disable,
    /// The zones the barriers were set against are gone: the session is disabled, the
    /// barriers dropped, and `Event::Invalidated` follows what that causes.
    Invalidate,
    /// The layout the last `Event::OutputsChanged` announced turned out to be the one the
    /// barriers were set against: barriers trigger again.
    Settled,
    Release {
        id: u32,
        /// Where the app suggests the cursor should come back, in logical space.
        position: Option<(f64, f64)>,
    },
    /// What the user allowed the session to capture: the keyboard is taken and the pointer
    /// locked only for what is in it. Nothing is, until this.
    Grant(Config),
    /// Where captured input goes from now on.
    Attach(Feed),
    /// An EIS client has gone: a capture it was receiving is over.
    ClientLost,
    /// The session is over: take everything down, say nothing.
    Close,
}

/// The protocols a capture session needs.
const REQUIRED: [&str; 6] = [
    "wl_compositor",
    "wl_shm",
    "wl_seat",
    "zwlr_layer_shell_v1",
    "zwp_pointer_constraints_v1",
    "zwp_relative_pointer_manager_v1",
];

/// Checks that the compositor has what a session needs, on a connection of its own.
pub(super) fn probe() -> Result<(), Error> {
    let connection =
        Connection::connect_to_env().map_err(|e| Error(format!("cannot connect: {e}")))?;
    let (list, _) = registry_queue_init::<Wl>(&connection)
        .map_err(|e| Error(format!("cannot list the globals: {e}")))?;
    let lacking = missing(&list);
    if lacking.is_empty() {
        Ok(())
    } else {
        Err(Error(format!(
            "the compositor does not offer {}",
            lacking.join(", ")
        )))
    }
}

/// The names of what `globals` lacks of what a session needs.
fn missing(globals: &GlobalList) -> Vec<&'static str> {
    globals.contents().with_list(|list| {
        REQUIRED
            .into_iter()
            .filter(|name| !list.iter().any(|g| g.interface == *name))
            .collect()
    })
}

struct Protocols {
    compositor: WlCompositor,
    shm: WlShm,
    shell: ZwlrLayerShellV1,
    constraints: ZwpPointerConstraintsV1,
    relative: ZwpRelativePointerManagerV1,
    /// Optional: without it the compositor's own key binds stay active during a capture.
    inhibit: Option<ZwpKeyboardShortcutsInhibitManagerV1>,
    /// Optional: it lets the thread notice layout changes.
    xdg_output: Option<ZxdgOutputManagerV1>,
}

struct Output {
    global: u32,
    proxy: WlOutput,
    xdg: Option<ZxdgOutputV1>,
    /// The connector, from `wl_output.name` (version 4).
    name: Option<String>,
}

struct Pointer {
    proxy: WlPointer,
    relative: ZwpRelativePointerV1,
}

/// How long after a strip is put on screen a pointer entering it is taken as having been
/// there already. A compositor tells a surface about the pointer over it as soon as it is
/// mapped, which is not a crossing: that takes the pointer moving in.
const MAPPING: Duration = Duration::from_millis(200);

/// A strip on screen.
struct Raised {
    key: u64,
    strip: Strip,
    surface: WlSurface,
    layer: ZwlrLayerSurfaceV1,
    buffer: Option<WlBuffer>,
    /// When it was put on screen.
    raised_at: Instant,
}

/// What a `wl_display.sync` is asked for: the thing to do once the compositor has caught up.
enum Settle {
    /// The strip has the keyboard: capture `id` can begin.
    Capture(u32),
    /// The lock has been dropped: move the pointer here.
    Warp((f64, f64)),
}

impl Raised {
    fn destroy(self) {
        if let Some(buffer) = self.buffer {
            buffer.destroy();
        }
        self.layer.destroy();
        self.surface.destroy();
    }
}

/// Where the pointer last entered a strip.
#[derive(Clone, Copy)]
struct Focus {
    key: u64,
    serial: u32,
    /// In logical space.
    position: (f64, f64),
}

/// A capture under way.
struct Capture {
    id: u32,
    barrier_id: u32,
    key: u64,
    position: (f64, f64),
    /// Made once the compositor has given the strip the keyboard: see [`Wl::capture`].
    lock: Option<ZwpLockedPointerV1>,
    inhibitor: Option<ZwpKeyboardShortcutsInhibitorV1>,
    /// The app has been told, and gets what the seat sends.
    announced: bool,
}

/// Scrolling gathered until the pointer's `frame`.
#[derive(Default)]
struct Scroll {
    /// Pixels, horizontal then vertical.
    smooth: [f64; 2],
    /// `v120` units, horizontal then vertical.
    discrete: [i32; 2],
    stop: [bool; 2],
}

impl Scroll {
    fn axis(axis: WEnum<wl_pointer::Axis>) -> Option<usize> {
        match axis {
            WEnum::Value(wl_pointer::Axis::HorizontalScroll) => Some(0),
            WEnum::Value(wl_pointer::Axis::VerticalScroll) => Some(1),
            _ => None,
        }
    }

    /// The input the gathered scrolling makes: one or the other of smooth and discrete (a
    /// wheel reports both, and an app must not scroll twice), then the stops.
    fn take(&mut self) -> Vec<Input> {
        let this = std::mem::take(self);
        let mut out = Vec::new();
        if this.discrete != [0, 0] {
            out.push(Input::ScrollDiscrete {
                dx: this.discrete[0],
                dy: this.discrete[1],
            });
        } else if this.smooth != [0.0, 0.0] {
            out.push(Input::Scroll {
                dx: this.smooth[0],
                dy: this.smooth[1],
            });
        }
        if this.stop != [false, false] {
            out.push(Input::ScrollStop {
                x: this.stop[0],
                y: this.stop[1],
            });
        }
        out
    }
}

/// What moves the pointer to where a release says the cursor should reappear.
enum Warper {
    /// Not needed yet; made on the first release that has a position.
    Unused,
    Ready(Injector),
    /// The compositor has no virtual pointer, or it could not be made.
    Unavailable,
}

/// Everything the thread works on.
struct Wl {
    qh: QueueHandle<Wl>,
    display: WlDisplay,
    protocols: Protocols,
    seat: WlSeat,
    seat_version: u32,
    pointer: Option<Pointer>,
    keyboard: Option<WlKeyboard>,
    keymap: SharedKeymap,
    outputs: Vec<Output>,
    machine: Machine,
    /// The barriers of the session, put on screen while it is enabled.
    barriers: Vec<Strip>,
    /// The rectangle the zones the barriers were placed on fill.
    bounds: Option<Bounds>,
    warper: Warper,
    raised: Vec<Raised>,
    next_key: u64,
    focus: Option<Focus>,
    capture: Option<Capture>,
    scroll: Scroll,
    /// What the app suggested for where the cursor returns, while a release is handled.
    hint: Option<(f64, f64)>,
    feed: Option<Feed>,
    granted: Config,
    /// The seat's last modifier state, as the keyboard's `modifiers` event gave it. A capture
    /// that begins gets it as it stood when the keyboard came to the strip.
    modifiers: Option<Input>,
    events: UnboundedSender<Event>,
    /// The monitors may have changed since the last notification.
    layout_dirty: bool,
    /// The `Event::OutputsChanged` the portal has not answered yet, with `Invalidate` or
    /// `Settled`. While there is one, or one is about to be sent, the layout is in flux and
    /// no barrier triggers: the zones an app would be activated against are about to be
    /// invalidated.
    layout_pending: u32,
    /// The first round trips are over: later output events are changes.
    ready: bool,
    stop: Option<LoopSignal>,
}

impl Wl {
    fn emit(&self, event: Event) {
        // The session may be gone already; nobody needs the event then.
        let _ = self.events.unbounded_send(event);
    }

    fn apply(&mut self, command: Command) {
        let effects = match command {
            Command::Barriers { strips, bounds } => {
                let effects = self.machine.disable();
                self.barriers = strips;
                self.bounds = bounds;
                effects
            }
            Command::Enable => self.machine.enable(),
            Command::Disable => self.machine.disable(),
            Command::Settled => {
                self.layout_pending = self.layout_pending.saturating_sub(1);
                return;
            }
            Command::Invalidate => {
                self.layout_pending = self.layout_pending.saturating_sub(1);
                let effects = self.machine.invalidated();
                self.barriers.clear();
                self.run(effects);
                self.emit(Event::Invalidated);
                return;
            }
            Command::Release { id, position } => {
                self.hint = position;
                let effects = self.machine.release(id);
                self.run(effects);
                self.hint = None;
                return;
            }
            Command::Grant(config) => {
                self.granted = config;
                return;
            }
            Command::Attach(feed) => {
                if let Some(keymap) = self.keymap.get() {
                    feed.keymap(keymap);
                }
                if let Some(capture) = self.capture.as_ref().filter(|c| c.announced) {
                    feed.start(capture.id);
                }
                self.feed = Some(feed);
                return;
            }
            Command::ClientLost => {
                // A new client may have taken its place already.
                if self.feed.as_ref().is_some_and(|feed| !feed.alive()) {
                    self.lost();
                }
                return;
            }
            Command::Close => {
                let effects = self.machine.close();
                self.run(effects);
                if let Some(stop) = &self.stop {
                    stop.stop();
                }
                return;
            }
        };
        self.run(effects);
    }

    fn run(&mut self, effects: Vec<Effect>) {
        for effect in effects {
            match effect {
                Effect::Raise => self.raise(),
                Effect::Lower => self.lower(),
                Effect::Capture { id, barrier_id } => self.capture(id, barrier_id),
                Effect::Release { id, tell } => self.release(id, tell),
                Effect::Disabled => self.emit(Event::Disabled),
            }
        }
    }

    fn raise(&mut self) {
        for strip in self.barriers.clone() {
            // Below wl_output v4 outputs have no name; the only one there is can be no other.
            let nameless_only = match self.outputs.as_slice() {
                [only] if only.name.is_none() => Some(only),
                _ => None,
            };
            let Some(output) = self
                .outputs
                .iter()
                .find(|o| o.name.as_deref() == Some(strip.output.as_str()))
                .or(nameless_only)
            else {
                log::warn!(
                    "barrier {} is on {}, which the compositor does not list",
                    strip.barrier_id,
                    strip.output
                );
                continue;
            };
            let key = self.next_key;
            self.next_key += 1;
            let surface = self.protocols.compositor.create_surface(&self.qh, key);
            let layer = self.protocols.shell.get_layer_surface(
                &surface,
                Some(&output.proxy),
                Layer::Overlay,
                NAMESPACE.into(),
                &self.qh,
                key,
            );
            let (dx, dy) = strip.offset();
            // Anchored to the edge it is on and to one corner, then moved along the edge.
            let (anchor, margin) = match strip.edge {
                Edge::Left => (Anchor::Left | Anchor::Top, (dy, 0, 0, 0)),
                Edge::Right => (Anchor::Right | Anchor::Top, (dy, 0, 0, 0)),
                Edge::Top => (Anchor::Top | Anchor::Left, (0, 0, 0, dx)),
                Edge::Bottom => (Anchor::Bottom | Anchor::Left, (0, 0, 0, dx)),
            };
            layer.set_anchor(anchor);
            layer.set_size(strip.width, strip.height);
            layer.set_margin(margin.0, margin.1, margin.2, margin.3);
            layer.set_exclusive_zone(-1);
            layer.set_keyboard_interactivity(KeyboardInteractivity::None);
            surface.commit();
            self.raised.push(Raised {
                key,
                strip,
                surface,
                layer,
                buffer: None,
                raised_at: Instant::now(),
            });
        }
    }

    fn lower(&mut self) {
        self.focus = None;
        for raised in self.raised.drain(..) {
            raised.destroy();
        }
    }

    /// Starts a capture: the strip takes the keyboard first, and the pointer is locked and
    /// the app told only once the compositor has caught up with that. Some compositors (sway)
    /// activate a lock only on the surface that has the keyboard, and a lock made before
    /// that is never activated, or is dropped when the focus settles.
    fn capture(&mut self, id: u32, barrier_id: u32) {
        let Some(focus) = self.focus else {
            return;
        };
        let (Some(pointer), Some(raised)) = (
            &self.pointer,
            self.raised.iter().find(|r| r.key == focus.key),
        ) else {
            return;
        };
        if self.granted.pointer {
            // No cursor image: the pointer is not on this machine's screen any more.
            pointer.proxy.set_cursor(focus.serial, None, 0, 0);
        }
        // What the keyboard says of the modifiers from here on is the capture's.
        self.modifiers = None;
        if self.granted.keyboard {
            raised
                .layer
                .set_keyboard_interactivity(KeyboardInteractivity::Exclusive);
        }
        raised.surface.commit();
        self.capture = Some(Capture {
            id,
            barrier_id,
            key: focus.key,
            position: focus.position,
            lock: None,
            inhibitor: None,
            announced: false,
        });
        self.display.sync(&self.qh, Settle::Capture(id));
    }

    /// The compositor has handled the strip taking the keyboard: lock the pointer and begin.
    fn begin(&mut self, id: u32) {
        let Some(capture) = self.capture.as_ref().filter(|c| c.id == id) else {
            return;
        };
        if self.layout_unsettled() {
            log::debug!("capture {id} is dropped: the monitors changed before it began");
            let effects = self.machine.release(id);
            self.run(effects);
            return;
        }
        if self.feed.as_ref().is_some_and(|feed| !feed.alive()) {
            // The app's EI client is gone: nobody would receive what is captured.
            log::debug!("capture {id} is dropped: the EIS client has gone");
            let effects = self.machine.release(id);
            self.run(effects);
            return;
        }
        let (Some(pointer), Some(raised)) = (
            &self.pointer,
            self.raised.iter().find(|r| r.key == capture.key),
        ) else {
            self.lost();
            return;
        };
        let lock = self.granted.pointer.then(|| {
            self.protocols.constraints.lock_pointer(
                &raised.surface,
                &pointer.proxy,
                None,
                Lifetime::Oneshot,
                &self.qh,
                (),
            )
        });
        let inhibitor = self
            .protocols
            .inhibit
            .as_ref()
            .filter(|_| self.granted.keyboard)
            .map(|manager| manager.inhibit_shortcuts(&raised.surface, &self.seat, &self.qh, ()));
        let (barrier_id, position) = (capture.barrier_id, capture.position);
        if let Some(capture) = &mut self.capture {
            capture.lock = lock;
            capture.inhibitor = inhibitor;
            capture.announced = true;
        }
        if let Some(feed) = &self.feed {
            feed.start(id);
            if self.granted.keyboard
                && let Some(modifiers) = self.modifiers.clone()
            {
                feed.input(modifiers);
            }
        }
        self.emit(Event::Activated {
            id,
            barrier_id,
            position,
        });
    }

    fn release(&mut self, id: u32, tell: bool) {
        let Some(capture) = self.capture.take() else {
            return;
        };
        // What the app holds is lifted before anything else changes.
        if let Some(feed) = &self.feed {
            feed.stop();
        }
        let position = self.hint.unwrap_or(capture.position);
        // A pointer that was not captured is where it was.
        let locked = capture.lock.is_some();
        let strip = self.raised.iter().find(|r| r.key == capture.key);
        if let Some(raised) = strip {
            if self.hint.is_some()
                && let Some(lock) = &capture.lock
            {
                // The hint is in the surface's own coordinates and takes effect with the
                // next commit; the compositor uses it when the lock goes.
                lock.set_cursor_position_hint(
                    position.0 - f64::from(raised.strip.x),
                    position.1 - f64::from(raised.strip.y),
                );
                raised.surface.commit();
            }
            raised
                .layer
                .set_keyboard_interactivity(KeyboardInteractivity::None);
            raised.surface.commit();
        }
        if let Some(lock) = capture.lock {
            lock.destroy();
        }
        if let Some(inhibitor) = capture.inhibitor {
            inhibitor.destroy();
        }
        if self.hint.is_some() && self.bounds.is_some() && locked {
            // Answered once the compositor has handled everything above.
            self.display.sync(&self.qh, Settle::Warp(position));
        }
        self.scroll = Scroll::default();
        if capture.announced && tell {
            self.emit(Event::Deactivated { id, position });
        }
    }

    /// Moves the pointer to `position` (logical space) with a virtual pointer.
    fn warp(&mut self, position: (f64, f64)) {
        let Some(bounds) = self.bounds else {
            return;
        };
        if matches!(self.warper, Warper::Unused) {
            self.warper = match Injector::connect(Devices {
                keyboard: false,
                pointer: true,
            }) {
                Ok(injector) => Warper::Ready(injector),
                Err(e) => {
                    log::debug!("cannot place the cursor after a capture: {e}");
                    Warper::Unavailable
                }
            };
        }
        if let Warper::Ready(injector) = &self.warper {
            injector.pointer_motion_absolute(
                None,
                position.0 - f64::from(bounds.x),
                position.1 - f64::from(bounds.y),
                f64::from(bounds.width),
                f64::from(bounds.height),
            );
        }
    }

    /// The capture cannot go on, through no request of the app's: the compositor ended it,
    /// or the app's EIS client has gone.
    fn lost(&mut self) {
        let effects = self.machine.lost();
        self.run(effects);
    }

    fn forward(&self, input: Input) {
        if permitted(&input, self.granted)
            && self.capture.as_ref().is_some_and(|c| c.announced)
            && let Some(feed) = &self.feed
        {
            feed.input(input);
        }
    }

    fn pointer_entered(&mut self, serial: u32, surface: &WlSurface, x: f64, y: f64) {
        let Some(key) = surface.data::<u64>().copied() else {
            return;
        };
        let Some(raised) = self.raised.iter().find(|r| r.key == key) else {
            return;
        };
        let position = (f64::from(raised.strip.x) + x, f64::from(raised.strip.y) + y);
        let barrier_id = raised.strip.barrier_id;
        self.focus = Some(Focus {
            key,
            serial,
            position,
        });
        if self.layout_unsettled() {
            log::debug!("the pointer reached barrier {barrier_id} while the monitors change");
            return;
        }
        if raised.raised_at.elapsed() < MAPPING {
            log::debug!("the pointer was already on barrier {barrier_id} when it appeared");
            return;
        }
        let effects = self.machine.crossed(barrier_id);
        self.run(effects);
    }

    fn pointer_left(&mut self, surface: &WlSurface) {
        let Some(key) = surface.data::<u64>().copied() else {
            return;
        };
        if self.focus.is_some_and(|f| f.key == key) {
            self.focus = None;
        }
        // Without the lock the pointer is free to leave, and the capture goes on.
        if self.granted.pointer && self.capture.as_ref().is_some_and(|c| c.key == key) {
            log::debug!("the pointer left the barrier under capture");
            self.lost();
        }
    }

    fn pointer_event(&mut self, event: wl_pointer::Event) {
        match event {
            wl_pointer::Event::Enter {
                serial,
                surface,
                surface_x,
                surface_y,
            } => self.pointer_entered(serial, &surface, surface_x, surface_y),
            wl_pointer::Event::Leave { surface, .. } => self.pointer_left(&surface),
            wl_pointer::Event::Button { button, state, .. } => self.forward(Input::Button {
                code: button,
                pressed: state == WEnum::Value(wl_pointer::ButtonState::Pressed),
            }),
            wl_pointer::Event::Axis { axis, value, .. } => {
                if let Some(axis) = Scroll::axis(axis) {
                    self.scroll.smooth[axis] += value;
                }
            }
            wl_pointer::Event::AxisValue120 { axis, value120 } => {
                if let Some(axis) = Scroll::axis(axis) {
                    self.scroll.discrete[axis] += value120;
                }
            }
            wl_pointer::Event::AxisDiscrete { axis, discrete } if self.seat_version < 8 => {
                if let Some(axis) = Scroll::axis(axis) {
                    self.scroll.discrete[axis] += discrete * CLICK;
                }
            }
            wl_pointer::Event::AxisStop { axis, .. } => {
                if let Some(axis) = Scroll::axis(axis) {
                    self.scroll.stop[axis] = true;
                }
            }
            wl_pointer::Event::Frame => {
                for input in self.scroll.take() {
                    self.forward(input);
                }
            }
            _ => {}
        }
    }

    fn keyboard_event(&mut self, event: wl_keyboard::Event) {
        match event {
            wl_keyboard::Event::Keymap { format, fd, size } => {
                if format == WEnum::Value(wl_keyboard::KeymapFormat::XkbV1) {
                    self.set_keymap(fd, size);
                } else {
                    log::warn!("the compositor's keymap is not XKB text");
                }
            }
            wl_keyboard::Event::Key { key, state, .. } => self.forward(Input::Key {
                code: key,
                pressed: state == WEnum::Value(wl_keyboard::KeyState::Pressed),
            }),
            wl_keyboard::Event::Modifiers {
                mods_depressed,
                mods_latched,
                mods_locked,
                group,
                ..
            } => {
                let modifiers = Input::Modifiers {
                    depressed: mods_depressed,
                    latched: mods_latched,
                    locked: mods_locked,
                    group,
                };
                self.modifiers = Some(modifiers.clone());
                self.forward(modifiers);
            }
            _ => {}
        }
    }

    fn set_keymap(&mut self, fd: OwnedFd, size: u32) {
        log::debug!("the compositor's keymap is {size} bytes");
        let keymap = Arc::new(Keymap::new(fd, size));
        // Sent again each time the seat switches keyboards: the app's keyboard is not made
        // anew for that, in the middle of a capture.
        if self.keymap.get().is_some_and(|old| old.same_text(&keymap)) {
            return;
        }
        self.keymap.set(keymap.clone());
        if let Some(feed) = &self.feed {
            feed.keymap(keymap);
        }
    }

    /// Follows the seat's pointer and keyboard as they come and go.
    fn seat_capabilities(&mut self, capabilities: Capability) {
        if capabilities.contains(Capability::Pointer) {
            if self.pointer.is_none() {
                let proxy = self.seat.get_pointer(&self.qh, ());
                let relative = self
                    .protocols
                    .relative
                    .get_relative_pointer(&proxy, &self.qh, ());
                self.pointer = Some(Pointer { proxy, relative });
            }
        } else if let Some(pointer) = self.pointer.take() {
            self.lost();
            pointer.relative.destroy();
            if pointer.proxy.version() >= 3 {
                pointer.proxy.release();
            }
        }
        if capabilities.contains(Capability::Keyboard) {
            if self.keyboard.is_none() {
                self.keyboard = Some(self.seat.get_keyboard(&self.qh, ()));
            }
        } else if let Some(keyboard) = self.keyboard.take()
            && keyboard.version() >= 3
        {
            keyboard.release();
        }
    }

    fn bind_output(&mut self, registry: &WlRegistry, global: u32, version: u32) {
        // Connector names arrived with version 4.
        let proxy: WlOutput = registry.bind(global, version.min(4), &self.qh, global);
        let xdg = self
            .protocols
            .xdg_output
            .as_ref()
            .map(|manager| manager.get_xdg_output(&proxy, &self.qh, global));
        self.outputs.push(Output {
            global,
            proxy,
            xdg,
            name: None,
        });
    }

    /// Whether the monitors changed and the portal has not yet taken the new layout in.
    fn layout_unsettled(&self) -> bool {
        self.layout_dirty || self.layout_pending > 0
    }

    fn layout_changed(&mut self) {
        if self.ready {
            self.layout_dirty = true;
        }
    }

    /// A strip got its size: give it the transparent buffer that maps it.
    fn configured(&mut self, key: u64, serial: u32, width: u32, height: u32) {
        let Some(raised) = self.raised.iter_mut().find(|r| r.key == key) else {
            return;
        };
        raised.layer.ack_configure(serial);
        if raised.buffer.is_some() {
            return;
        }
        let (width, height) = (
            if width > 0 { width } else { raised.strip.width },
            if height > 0 {
                height
            } else {
                raised.strip.height
            },
        );
        match transparent_buffer(&self.protocols.shm, &self.qh, width, height) {
            Ok(buffer) => {
                raised.surface.attach(Some(&buffer), 0, 0);
                raised.surface.commit();
                raised.buffer = Some(buffer);
            }
            Err(e) => log::warn!(
                "cannot make the buffer of barrier {}: {e}",
                raised.strip.barrier_id
            ),
        }
    }

    /// The compositor took a strip away, most likely with its output.
    fn closed(&mut self, key: u64) {
        let Some(at) = self.raised.iter().position(|r| r.key == key) else {
            return;
        };
        log::debug!("the compositor closed the surface of a barrier");
        if self.capture.as_ref().is_some_and(|c| c.key == key) {
            self.lost();
        }
        if self.focus.is_some_and(|f| f.key == key) {
            self.focus = None;
        }
        self.raised.remove(at).destroy();
    }

    /// Runs after each batch of events.
    fn settle(&mut self) {
        if self.layout_dirty {
            self.layout_dirty = false;
            self.layout_pending += 1;
            self.emit(Event::OutputsChanged);
        }
    }

    /// The session is closing: nothing stays on the compositor.
    fn shutdown(&mut self) {
        let effects = self.machine.close();
        self.run(effects);
    }
}

/// Whether the session may pass `input` on: keys and modifiers need the keyboard, everything
/// else the pointer.
fn permitted(input: &Input, granted: Config) -> bool {
    match input {
        Input::Key { .. } | Input::Modifiers { .. } => granted.keyboard,
        _ => granted.pointer,
    }
}

/// A fully transparent ARGB buffer of `width` × `height`.
fn transparent_buffer(
    shm: &WlShm,
    qh: &QueueHandle<Wl>,
    width: u32,
    height: u32,
) -> std::io::Result<WlBuffer> {
    let size = u64::from(width) * u64::from(height) * 4;
    let file = std::fs::File::from(memfd_create(c"xdpg-input-capture", MFdFlags::MFD_CLOEXEC)?);
    file.set_len(size)?;
    let size = i32::try_from(size).map_err(std::io::Error::other)?;
    let pool = shm.create_pool(file.as_fd(), size, qh, ());
    let buffer = pool.create_buffer(
        0,
        width as i32,
        height as i32,
        width as i32 * 4,
        wl_shm::Format::Argb8888,
        qh,
        (),
    );
    pool.destroy();
    Ok(buffer)
}

fn bind<I>(
    list: &GlobalList,
    qh: &QueueHandle<Wl>,
    versions: std::ops::RangeInclusive<u32>,
    name: &str,
) -> Result<I, Error>
where
    I: Proxy + 'static,
    Wl: Dispatch<I, ()>,
{
    list.bind(qh, versions, ())
        .map_err(|e| Error(format!("the compositor has no {name}: {e}")))
}

/// Connects, binds what a session needs, and runs on a thread of its own until the commands
/// stop. Answers once the compositor has told everything it will about its seat and outputs.
pub(super) fn spawn(
    events: UnboundedSender<Event>,
    keymap: SharedKeymap,
) -> Result<(Sender<Command>, std::thread::JoinHandle<()>), Error> {
    let (commands, channel) = channel::channel();
    let (ready_tx, ready_rx) = std::sync::mpsc::channel();
    let thread = std::thread::Builder::new()
        .name("input-capture".into())
        .spawn(move || run(events, keymap, channel, ready_tx))
        .map_err(|e| Error(format!("cannot start the input capture thread: {e}")))?;
    match ready_rx.recv() {
        Ok(Ok(())) => Ok((commands, thread)),
        Ok(Err(e)) => Err(e),
        Err(_) => Err(Error(
            "the input capture thread ended while starting".into(),
        )),
    }
}

fn run(
    events: UnboundedSender<Event>,
    keymap: SharedKeymap,
    commands: Channel<Command>,
    ready: std::sync::mpsc::Sender<Result<(), Error>>,
) {
    let mut event_loop = match EventLoop::<Wl>::try_new() {
        Ok(event_loop) => event_loop,
        Err(e) => {
            let _ = ready.send(Err(Error(format!("cannot start the event loop: {e}"))));
            return;
        }
    };
    let (mut wl, queue, connection) = match connect(events, keymap) {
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
        .map_err(|e| Error(format!("cannot watch the Wayland connection: {e}")))
        .and_then(|()| {
            handle
                .insert_source(commands, |event, _, wl| match event {
                    ChannelEvent::Msg(command) => wl.apply(command),
                    ChannelEvent::Closed => {
                        if let Some(stop) = &wl.stop {
                            stop.stop();
                        }
                    }
                })
                .map(|_| ())
                .map_err(|e| Error(format!("cannot watch the command channel: {e}")))
        });
    if let Err(e) = inserted {
        let _ = ready.send(Err(e));
        return;
    }
    wl.ready = true;
    let _ = ready.send(Ok(()));
    let result = event_loop.run(None, &mut wl, |wl| wl.settle());
    match result {
        Ok(()) => {}
        Err(e) => {
            log::warn!("the input capture connection failed: {e}");
            wl.emit(Event::Gone);
        }
    }
    wl.shutdown();
    if let Err(e) = connection.flush() {
        log::debug!("cannot flush the last input capture requests: {e}");
    }
}

fn connect(
    events: UnboundedSender<Event>,
    keymap: SharedKeymap,
) -> Result<(Wl, EventQueue<Wl>, Connection), Error> {
    let connection =
        Connection::connect_to_env().map_err(|e| Error(format!("cannot connect: {e}")))?;
    let (list, mut queue) = registry_queue_init::<Wl>(&connection)
        .map_err(|e| Error(format!("cannot list the globals: {e}")))?;
    let qh = queue.handle();
    let lacking = missing(&list);
    if !lacking.is_empty() {
        return Err(Error(format!(
            "the compositor does not offer {}",
            lacking.join(", ")
        )));
    }
    let seat: WlSeat = list
        .bind(&qh, 1..=8, ())
        .map_err(|e| Error(format!("no wl_seat: {e}")))?;
    let protocols = Protocols {
        compositor: bind(&list, &qh, 1..=4, "wl_compositor")?,
        shm: bind(&list, &qh, 1..=1, "wl_shm")?,
        shell: bind(&list, &qh, 1..=4, "zwlr_layer_shell_v1")?,
        constraints: bind(&list, &qh, 1..=1, "zwp_pointer_constraints_v1")?,
        relative: bind(&list, &qh, 1..=1, "zwp_relative_pointer_manager_v1")?,
        inhibit: bind(
            &list,
            &qh,
            1..=1,
            "zwp_keyboard_shortcuts_inhibit_manager_v1",
        )
        .ok(),
        xdg_output: bind(&list, &qh, 1..=3, "zxdg_output_manager_v1").ok(),
    };
    if protocols.inhibit.is_none() {
        log::info!(
            "the compositor cannot inhibit its shortcuts: its key binds stay active during a capture"
        );
    }
    let seat_version = seat.version();
    let mut wl = Wl {
        qh: qh.clone(),
        display: connection.display(),
        protocols,
        seat,
        seat_version,
        pointer: None,
        keyboard: None,
        keymap,
        outputs: Vec::new(),
        machine: Machine::new(),
        barriers: Vec::new(),
        bounds: None,
        warper: Warper::Unused,
        raised: Vec::new(),
        next_key: 1,
        focus: None,
        capture: None,
        scroll: Scroll::default(),
        hint: None,
        feed: None,
        events,
        layout_dirty: false,
        layout_pending: 0,
        granted: Config::default(),
        modifiers: None,
        ready: false,
        stop: None,
    };
    let outputs: Vec<(u32, u32)> = list.contents().with_list(|globals| {
        globals
            .iter()
            .filter(|g| g.interface == WlOutput::interface().name)
            .map(|g| (g.name, g.version))
            .collect()
    });
    for (name, version) in outputs {
        wl.bind_output(list.registry(), name, version);
    }
    // The seat's capabilities, the connector names, and the keymap that comes with the
    // keyboard.
    for _ in 0..2 {
        queue
            .roundtrip(&mut wl)
            .map_err(|e| Error(format!("the compositor stopped answering: {e}")))?;
    }
    Ok((wl, queue, connection))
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
                wl.layout_changed();
            }
            wl_registry::Event::GlobalRemove { name } => {
                if let Some(at) = wl.outputs.iter().position(|o| o.global == name) {
                    let gone = wl.outputs.remove(at);
                    if let Some(xdg) = gone.xdg {
                        xdg.destroy();
                    }
                    if gone.proxy.version() >= 3 {
                        gone.proxy.release();
                    }
                    wl.layout_changed();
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
            wl.seat_capabilities(capabilities);
        }
    }
}

impl Dispatch<WlPointer, ()> for Wl {
    fn event(
        wl: &mut Self,
        _: &WlPointer,
        event: wl_pointer::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        wl.pointer_event(event);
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
        wl.keyboard_event(event);
    }
}

impl Dispatch<ZwpRelativePointerV1, ()> for Wl {
    fn event(
        wl: &mut Self,
        _: &ZwpRelativePointerV1,
        event: zwp_relative_pointer_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let zwp_relative_pointer_v1::Event::RelativeMotion { dx, dy, .. } = event {
            wl.forward(Input::Motion { dx, dy });
        }
    }
}

impl Dispatch<ZwpLockedPointerV1, ()> for Wl {
    fn event(
        wl: &mut Self,
        lock: &ZwpLockedPointerV1,
        event: zwp_locked_pointer_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let zwp_locked_pointer_v1::Event::Unlocked = event
            && wl
                .capture
                .as_ref()
                .is_some_and(|c| c.lock.as_ref() == Some(lock))
        {
            log::debug!("the compositor unlocked the pointer under capture");
            wl.lost();
        }
    }
}

impl Dispatch<ZwpKeyboardShortcutsInhibitorV1, ()> for Wl {
    fn event(
        _: &mut Self,
        _: &ZwpKeyboardShortcutsInhibitorV1,
        event: zwp_keyboard_shortcuts_inhibitor_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        log::debug!("keyboard shortcuts inhibitor: {event:?}");
    }
}

impl Dispatch<ZwlrLayerSurfaceV1, u64> for Wl {
    fn event(
        wl: &mut Self,
        _: &ZwlrLayerSurfaceV1,
        event: zwlr_layer_surface_v1::Event,
        key: &u64,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            zwlr_layer_surface_v1::Event::Configure {
                serial,
                width,
                height,
            } => wl.configured(*key, serial, width, height),
            zwlr_layer_surface_v1::Event::Closed => wl.closed(*key),
            _ => {}
        }
    }
}

impl Dispatch<WlCallback, Settle> for Wl {
    fn event(
        wl: &mut Self,
        _: &WlCallback,
        event: wl_callback::Event,
        settle: &Settle,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_callback::Event::Done { .. } = event {
            match settle {
                Settle::Capture(id) => wl.begin(*id),
                Settle::Warp(position) => wl.warp(*position),
            }
        }
    }
}

impl Dispatch<WlSurface, u64> for Wl {
    fn event(
        _: &mut Self,
        _: &WlSurface,
        _: <WlSurface as Proxy>::Event,
        _: &u64,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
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
        match event {
            wl_output::Event::Name { name } => {
                if let Some(output) = wl.outputs.iter_mut().find(|o| o.global == *global) {
                    output.name = Some(name);
                }
                wl.layout_changed();
            }
            wl_output::Event::Done
            | wl_output::Event::Geometry { .. }
            | wl_output::Event::Mode { .. }
            | wl_output::Event::Scale { .. } => wl.layout_changed(),
            _ => {}
        }
    }
}

impl Dispatch<ZxdgOutputV1, u32> for Wl {
    fn event(
        wl: &mut Self,
        _: &ZxdgOutputV1,
        event: zxdg_output_v1::Event,
        _: &u32,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if matches!(
            event,
            zxdg_output_v1::Event::LogicalPosition { .. }
                | zxdg_output_v1::Event::LogicalSize { .. }
                | zxdg_output_v1::Event::Done
        ) {
            wl.layout_changed();
        }
    }
}

delegate_noop!(Wl: ignore WlCompositor);
delegate_noop!(Wl: ignore WlShm);
delegate_noop!(Wl: ignore WlShmPool);
delegate_noop!(Wl: ignore WlBuffer);
delegate_noop!(Wl: ignore WlRegion);
delegate_noop!(Wl: ignore ZwlrLayerShellV1);
delegate_noop!(Wl: ignore ZwpPointerConstraintsV1);
delegate_noop!(Wl: ignore ZwpRelativePointerManagerV1);
delegate_noop!(Wl: ignore ZwpKeyboardShortcutsInhibitManagerV1);
delegate_noop!(Wl: ignore ZxdgOutputManagerV1);

#[cfg(test)]
mod tests {
    use super::*;

    const MOTION: Input = Input::Motion { dx: 1.0, dy: 0.0 };
    const KEY: Input = Input::Key {
        code: 30,
        pressed: true,
    };
    const MODIFIERS: Input = Input::Modifiers {
        depressed: 1,
        latched: 0,
        locked: 0,
        group: 0,
    };

    #[test]
    fn only_what_was_granted_is_passed_on() {
        let nothing = Config::default();
        let pointer = Config {
            keyboard: false,
            pointer: true,
        };
        let keyboard = Config {
            keyboard: true,
            pointer: false,
        };
        for input in [&MOTION, &KEY, &MODIFIERS] {
            assert!(!permitted(input, nothing), "{input:?}");
        }
        assert!(permitted(&MOTION, pointer));
        assert!(permitted(
            &Input::Button {
                code: 0x110,
                pressed: true
            },
            pointer
        ));
        assert!(permitted(&Input::Scroll { dx: 0.0, dy: 1.0 }, pointer));
        assert!(!permitted(&KEY, pointer));
        assert!(!permitted(&MODIFIERS, pointer));
        assert!(permitted(&KEY, keyboard));
        assert!(permitted(&MODIFIERS, keyboard));
        assert!(!permitted(&MOTION, keyboard));
        assert!(!permitted(
            &Input::ScrollStop { x: true, y: false },
            keyboard
        ));
    }
}
