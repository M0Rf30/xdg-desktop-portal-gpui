//! Input capture for the InputCapture portal: the compositor-facing half of a session.
//!
//! A [`Capturer`] watches the barriers an app asked for, tells when the pointer crosses one,
//! and from then on takes the pointer and keyboard away from the local desktop and feeds
//! them to an EIS server ([`eis`]) whose client end the app holds. The pieces:
//!
//! - [`geometry`]: zones, barriers, and the strips that detect them, as pure functions.
//! - [`machine`]: what enabling, crossing, releasing and disabling mean for a session, as
//!   pure state.
//! - `wayland`: the thread that puts the strips on screen and handles the pointer and keyboard.
//! - [`eis`]: the receiver-context EIS server the captured input goes to.
//!
//! This works on any compositor that has `wlr-layer-shell`, `pointer-constraints` and
//! `relative-pointer`: sway, Hyprland, niri, river and the like. It does not on GNOME or KDE,
//! which have their own backends. See [`supported`].

pub mod eis;
pub mod geometry;
pub mod machine;
mod wayland;

use std::{
    io,
    os::fd::OwnedFd,
    sync::{Arc, Mutex},
    thread::JoinHandle,
};

use calloop::channel::Sender;
use futures::channel::mpsc::UnboundedSender;

use crate::virtual_input::Keymap;
use geometry::Strip;
use wayland::Command;

/// Why input capture cannot be had.
#[derive(Debug)]
pub struct Error(pub String);

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Error {}

/// What happens to a session, as the portal turns into signals.
#[derive(Clone, Debug, PartialEq)]
pub enum Event {
    /// The pointer crossed barrier `barrier_id` and a capture began.
    Activated {
        id: u32,
        barrier_id: u32,
        /// Where it crossed, in logical space.
        position: (f64, f64),
    },
    /// The compositor ended the capture `id`. Not sent for one the app ended with `Release`,
    /// `Disable` or by closing the session, which the app knows of already.
    Deactivated { id: u32, position: (f64, f64) },
    /// The session was disabled by something other than the app: the monitors changed or
    /// the compositor connection went away.
    Disabled,
    /// The monitors may have changed, and no barrier triggers until the answer to this
    /// arrives: [`Capturer::invalidate`] or [`Capturer::settled`].
    OutputsChanged,
    /// Follows everything an `Invalidate` caused, so the app can be told its zones are gone
    /// after it has been told its session is disabled, not before.
    Invalidated,
    /// The compositor connection is gone, and with it the session.
    Gone,
}

/// The compositor's keymap, shared between the Wayland thread that learns it and the sessions
/// that start an EIS server later.
#[derive(Clone, Default)]
pub(crate) struct SharedKeymap(Arc<Mutex<Option<Arc<Keymap>>>>);

impl SharedKeymap {
    fn get(&self) -> Option<Arc<Keymap>> {
        self.0.lock().ok()?.clone()
    }

    fn set(&self, keymap: Arc<Keymap>) {
        if let Ok(mut slot) = self.0.lock() {
            *slot = Some(keymap);
        }
    }
}

/// Whether this compositor can do input capture at all; says why not when it cannot.
/// Connects, so call it on a thread that may block.
pub fn supported() -> Result<(), Error> {
    wayland::probe()
}

/// One session's capture engine. Dropping it takes its surfaces down, ends a capture under
/// way, and joins the thread.
pub struct Capturer {
    commands: Option<Sender<Command>>,
    thread: Option<JoinHandle<()>>,
    keymap: SharedKeymap,
}

impl Capturer {
    /// Connects to the compositor; `events` receives what happens. Blocks.
    pub fn connect(events: UnboundedSender<Event>) -> Result<Self, Error> {
        let keymap = SharedKeymap::default();
        let (commands, thread) = wayland::spawn(events, keymap.clone())?;
        Ok(Self {
            commands: Some(commands),
            thread: Some(thread),
            keymap,
        })
    }

    fn send(&self, command: Command) {
        if let Some(commands) = &self.commands
            && commands.send(command).is_err()
        {
            log::debug!("the input capture thread is gone");
        }
    }

    /// Starts the EIS server of the session and hands back the app's end of it. Captured input
    /// goes to this server from now on.
    pub fn serve_eis(&self, config: eis::Config) -> io::Result<(eis::Server, OwnedFd)> {
        let keymap = self.keymap.get();
        log::debug!(
            "serving EIS for {config:?}, the compositor's keymap is {}",
            if keymap.is_some() {
                "known"
            } else {
                "not known yet"
            }
        );
        let commands = self.commands.clone();
        let (server, fd) = eis::Server::start(config, keymap, move || {
            // Fails when the capture thread has ended, which has no capture left to end.
            if let Some(commands) = commands {
                let _ = commands.send(Command::ClientLost);
            }
        })?;
        self.send(Command::Grant(config));
        self.send(Command::Attach(server.feed()));
        Ok((server, fd))
    }

    /// Replaces the barriers, which were placed on `zones`. The session is suspended until
    /// [`Capturer::enable`].
    pub fn set_barriers(&self, strips: Vec<Strip>, zones: &[geometry::Zone]) {
        self.send(Command::Barriers {
            strips,
            bounds: geometry::Bounds::of(zones),
        });
    }

    pub fn enable(&self) {
        self.send(Command::Enable);
    }

    pub fn disable(&self) {
        self.send(Command::Disable);
    }

    /// The zones the barriers were set against changed: the session is disabled and its
    /// barriers dropped, and [`Event::Invalidated`] follows.
    pub fn invalidate(&self) {
        self.send(Command::Invalidate);
    }

    /// The layout after an [`Event::OutputsChanged`] is the one the barriers were placed on:
    /// they trigger again. Every `OutputsChanged` is answered with this or
    /// [`Capturer::invalidate`]; until then, no barrier triggers.
    pub fn settled(&self) {
        self.send(Command::Settled);
    }

    /// Ends the capture `id`, with the app's idea of where the cursor should reappear.
    pub fn release(&self, id: u32, position: Option<(f64, f64)>) {
        self.send(Command::Release { id, position });
    }
}

impl Drop for Capturer {
    fn drop(&mut self) {
        self.send(Command::Close);
        self.commands = None;
        if let Some(thread) = self.thread.take()
            && thread.join().is_err()
        {
            log::warn!("the input capture thread panicked");
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use futures::channel::mpsc::{UnboundedReceiver, unbounded};
    use reis::event::EiEvent;

    use super::{
        eis::testing::Client,
        geometry::{Barrier, Zone, place},
        *,
    };
    use crate::{outputs, virtual_input};

    /// Waits for an event of `events` that `wanted` picks.
    fn wait_for<T>(
        events: &mut UnboundedReceiver<Event>,
        mut wanted: impl FnMut(&Event) -> Option<T>,
    ) -> T {
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            match events.try_recv() {
                Ok(event) => {
                    if let Some(found) = wanted(&event) {
                        return found;
                    }
                }
                Err(futures::channel::mpsc::TryRecvError::Closed) => {
                    panic!("the capture engine ended")
                }
                Err(futures::channel::mpsc::TryRecvError::Empty) => {
                    std::thread::sleep(Duration::from_millis(20));
                }
            }
        }
        panic!("the event never came");
    }

    /// The next EIS event that `wanted` picks, skipping frame boundaries and what it refuses.
    fn next_ei<T>(client: &Client, mut wanted: impl FnMut(&EiEvent) -> Option<T>) -> T {
        loop {
            let event = client.next();
            if let Some(found) = wanted(&event) {
                return found;
            }
        }
    }

    /// Needs any Wayland compositor with `zwlr_layer_shell_v1`, `zwp_pointer_constraints_v1`
    /// and `zwp_relative_pointer_manager_v1` (the host niri will do, it is only asked for its
    /// globals): `cargo test -- --ignored host_compositor_has_what_capture_needs`.
    #[test]
    #[ignore = "needs a live Wayland compositor"]
    fn host_compositor_has_what_capture_needs() {
        supported().unwrap_or_else(|e| panic!("{e}"));
        let zones = Zone::all(&outputs::list().expect("the outputs are listed"));
        assert!(!zones.is_empty(), "the compositor has a monitor");
        // The right edge of the last monitor is a valid barrier on any layout.
        let last = zones.last().expect("a zone");
        let right = i32::try_from(i64::from(last.x) + i64::from(last.width)).expect("fits");
        let barrier = Barrier {
            id: 1,
            x1: right,
            y1: last.y,
            x2: right,
            y2: last.y + last.height as i32 - 1,
        };
        place(&barrier, &zones)
            .unwrap_or_else(|e| panic!("the outer right edge of {last:?} is refused: {e}"));
    }

    /// Captures the pointer and keyboard from a real compositor and checks what an EIS
    /// receiver sees. Needs a compositor with the globals above and the virtual keyboard and
    /// pointer protocols, with nothing else touching the pointer: a headless sway with a
    /// private `XDG_RUNTIME_DIR` (`WLR_BACKENDS=headless WLR_LIBINPUT_NO_DEVICES=1
    /// WLR_RENDERER=pixman sway -c <config>`) and its `WAYLAND_DISPLAY` set. Such a sway has
    /// no keyboard for the injector to take a keymap from, so something has to hold a virtual
    /// keyboard open while the test runs, for instance `wtype -s 900000`:
    /// `cargo test -- --ignored live_capture`.
    #[test]
    #[ignore = "needs a headless sway session of its own"]
    fn live_capture_round_trip() {
        // The virtual devices come first: a compositor without input devices gives its seat
        // no pointer or keyboard before they exist.
        let injector = virtual_input::Injector::connect(virtual_input::Devices {
            keyboard: true,
            pointer: true,
        })
        .unwrap_or_else(|e| panic!("{e}"));
        let layout = outputs::list().expect("the outputs are listed");
        let zones = Zone::all(&layout);
        let desktop_width = zones
            .iter()
            .map(|z| i64::from(z.x) + i64::from(z.width))
            .max()
            .expect("a zone");
        let desktop_height = zones
            .iter()
            .map(|z| i64::from(z.y) + i64::from(z.height))
            .max()
            .expect("a zone");
        let last = zones
            .iter()
            .find(|z| i64::from(z.x) + i64::from(z.width) == desktop_width)
            .expect("a zone at the right end");
        let barrier = Barrier {
            id: 9,
            x1: desktop_width as i32,
            y1: last.y,
            x2: desktop_width as i32,
            y2: last.y + last.height as i32 - 1,
        };
        let strip = place(&barrier, &zones).expect("the right edge is a barrier");

        let (events, mut received) = unbounded();
        let capturer = Capturer::connect(events).unwrap_or_else(|e| panic!("{e}"));
        let (_server, fd) = capturer
            .serve_eis(eis::Config {
                keyboard: true,
                pointer: true,
            })
            .expect("the EIS server starts");
        let client = Client::receiver(fd);
        let devices = client.bind_all(2);
        assert_eq!(devices.len(), 2);

        let goto = |x: f64, y: f64| {
            injector.pointer_motion_absolute(
                None,
                x,
                y,
                desktop_width as f64,
                desktop_height as f64,
            );
        };
        let middle = (desktop_width as f64 / 2.0, desktop_height as f64 / 2.0);
        let edge_y = f64::from(strip.y) + f64::from(strip.height) / 2.0;
        goto(middle.0, middle.1);

        // Nothing happens while the session is disabled, even at the edge.
        capturer.set_barriers(vec![strip.clone()], &zones);
        goto(desktop_width as f64 - 0.5, edge_y);
        std::thread::sleep(Duration::from_millis(300));
        assert!(
            matches!(
                received.try_recv(),
                Err(futures::channel::mpsc::TryRecvError::Empty)
            ),
            "no event before enable"
        );
        goto(middle.0, middle.1);

        capturer.enable();
        std::thread::sleep(Duration::from_millis(300));
        goto(desktop_width as f64 - 0.5, edge_y);
        let (id, position) = wait_for(&mut received, |e| match e {
            Event::Activated {
                id,
                barrier_id: 9,
                position,
            } => Some((*id, *position)),
            _ => None,
        });
        assert!(
            (position.0 - (desktop_width as f64 - 0.5)).abs() <= 1.0,
            "crossed at the right edge: {position:?}"
        );
        next_ei(&client, |e| match e {
            EiEvent::DeviceStartEmulating(start) => {
                assert_eq!(start.sequence, id, "the sequence is the activation id");
                Some(())
            }
            _ => None,
        });

        // Relative motion arrives although the cursor is held at the edge.
        injector.pointer_motion(5.0, 3.0);
        let (dx, dy) = next_ei(&client, |e| match e {
            EiEvent::PointerMotion(m) => Some((m.dx, m.dy)),
            _ => None,
        });
        assert!(
            (dx - 5.0).abs() < 0.01 && (dy - 3.0).abs() < 0.01,
            "{dx} {dy}"
        );

        injector.button(0x110, true);
        injector.button(0x110, false);
        let pressed = next_ei(&client, |e| match e {
            EiEvent::Button(b) if b.button == 0x110 => Some(b.state),
            _ => None,
        });
        assert_eq!(pressed, reis::ei::button::ButtonState::Press);

        injector.key(30, true);
        injector.key(30, false);
        let key = next_ei(&client, |e| match e {
            EiEvent::KeyboardKey(k) => Some((k.key, k.state)),
            _ => None,
        });
        assert_eq!(key, (30, reis::ei::keyboard::KeyState::Press));

        // The app's own release is answered by its return: the sequence ends, nothing is said.
        capturer.release(id, Some(middle));
        next_ei(&client, |e| {
            matches!(e, EiEvent::DeviceStopEmulating(_)).then_some(())
        });

        // The cursor came back where the app said, not at the edge it left from: a nudge
        // out of the strip and back into it, which would trigger the barrier again if the
        // cursor were still there, does nothing.
        std::thread::sleep(Duration::from_millis(300));
        injector.pointer_motion(-10.0, 0.0);
        injector.pointer_motion(10.0, 0.0);
        std::thread::sleep(Duration::from_millis(500));
        while let Ok(event) = received.try_recv() {
            assert!(
                !matches!(event, Event::Activated { .. }),
                "the cursor was left at the barrier"
            );
        }

        // The barrier works again, under a new id.
        goto(middle.0, middle.1);
        std::thread::sleep(Duration::from_millis(300));
        goto(desktop_width as f64 - 0.5, edge_y);
        let again = wait_for(&mut received, |e| match e {
            Event::Activated { id, .. } => Some(*id),
            _ => None,
        });
        assert_ne!(again, id);

        // Disabling during a capture ends it, without a word to the app.
        capturer.disable();
        next_ei(&client, |e| {
            matches!(e, EiEvent::DeviceStopEmulating(_)).then_some(())
        });
        std::thread::sleep(Duration::from_millis(300));
        while let Ok(event) = received.try_recv() {
            assert!(
                !matches!(event, Event::Deactivated { .. } | Event::Disabled),
                "the app's own disable was announced: {event:?}"
            );
        }

        // What the compositor side does to a capture is announced, in this order.
        capturer.enable();
        std::thread::sleep(Duration::from_millis(300));
        goto(middle.0, middle.1);
        std::thread::sleep(Duration::from_millis(300));
        goto(desktop_width as f64 - 0.5, edge_y);
        let last = wait_for(&mut received, |e| match e {
            Event::Activated { id, .. } => Some(*id),
            _ => None,
        });
        capturer.invalidate();
        wait_for(&mut received, |e| {
            matches!(e, Event::Deactivated { id, .. } if *id == last).then_some(())
        });
        wait_for(&mut received, |e| {
            matches!(e, Event::Disabled).then_some(())
        });
    }

    /// A session allowed the keyboard only: the pointer is neither locked nor hidden, so it
    /// leaving the strip does not end the capture, the app gets a keyboard and no pointer, and
    /// the capture goes on until the app releases it. Same setup as
    /// `live_capture_round_trip`: `cargo test -- --ignored live_keyboard_only`.
    #[test]
    #[ignore = "needs a headless sway session of its own"]
    fn live_keyboard_only_grant() {
        let injector = virtual_input::Injector::connect(virtual_input::Devices {
            keyboard: true,
            pointer: true,
        })
        .unwrap_or_else(|e| panic!("{e}"));
        let zones = Zone::all(&outputs::list().expect("the outputs are listed"));
        let right = zones
            .iter()
            .map(|z| i64::from(z.x) + i64::from(z.width))
            .max()
            .expect("a zone");
        let top = zones.iter().map(|z| z.y).min().expect("a zone");
        let height = zones.iter().map(|z| z.height).max().expect("a zone");
        let barrier = Barrier {
            id: 3,
            x1: right as i32,
            y1: top,
            x2: right as i32,
            y2: top + height as i32 - 1,
        };
        let strip = place(&barrier, &zones).expect("the right edge is a barrier");
        let (events, mut received) = unbounded();
        let capturer = Capturer::connect(events).unwrap_or_else(|e| panic!("{e}"));
        let (_server, fd) = capturer
            .serve_eis(eis::Config {
                keyboard: true,
                pointer: false,
            })
            .expect("the EIS server starts");
        let client = Client::receiver(fd);
        let devices = client.bind(reis::event::DeviceCapability::Keyboard.into(), 1);
        assert_eq!(devices[0].name(), Some("keyboard"));

        capturer.set_barriers(vec![strip.clone()], &zones);
        capturer.enable();
        std::thread::sleep(Duration::from_millis(300));
        let (w, h) = (right as f64, f64::from(top) + f64::from(height));
        let edge_y = f64::from(strip.y) + f64::from(strip.height) / 2.0;
        injector.pointer_motion_absolute(None, w / 2.0, h / 2.0, w, h);
        std::thread::sleep(Duration::from_millis(300));
        injector.pointer_motion_absolute(None, w - 0.5, edge_y, w, h);
        let id = wait_for(&mut received, |e| match e {
            Event::Activated { id, .. } => Some(*id),
            _ => None,
        });
        // The pointer is free: moving it away leaves the capture as it is.
        injector.pointer_motion_absolute(None, w / 2.0, h / 2.0, w, h);
        std::thread::sleep(Duration::from_millis(500));
        while let Ok(event) = received.try_recv() {
            assert!(
                !matches!(event, Event::Deactivated { .. }),
                "the pointer was locked or its leaving ended the capture: {event:?}"
            );
        }
        capturer.release(id, None);
        next_ei(&client, |e| {
            matches!(e, EiEvent::DeviceStopEmulating(_)).then_some(())
        });
    }
}
