//! What GPUI cannot do for a dialog, done on its Wayland connection: parenting it to another
//! client's window and asking for an activation token.
//!
//! GPUI's Wayland platform is a libwayland client, and `raw-window-handle` hands out its
//! `wl_display` and a window's `wl_surface`. The display is wrapped a second time with
//! [`Backend::from_foreign_display`], which makes a connection of ours on the same socket with
//! an event queue of its own: GPUI keeps dispatching its objects, and this module dispatches
//! the few it creates. GPUI's loop reads the socket for both queues, so what arrives for ours
//! waits there until [`Private::drain`] or a roundtrip runs it.
//!
//! * **Parent.** The portal's `parent_window` is `wayland:HANDLE` when the app exported its
//!   toplevel with `xdg_exporter_v2`. `zxdg_importer_v2.import_toplevel` names that window and
//!   `set_parent_of` makes it the parent of the dialog's surface. Compositors treat a toplevel
//!   with a parent as a transient: sway and Hyprland float it above the parent, and a
//!   compositor that keeps modal dialogs attached (GNOME) does so. The parent has to be set
//!   before the dialog is mapped, because tiling compositors decide whether to float a window
//!   when it first appears, so [`open`] is called while the window is being opened, before
//!   its first frame.
//! * **Activation token.** The AppChooser answers with a token the chosen app activates its
//!   window with, which a compositor only honours when it comes from a user's action. GPUI
//!   keeps the serial of the last input event to itself, so a `wl_keyboard` of ours on the same
//!   seat follows the key presses and enters, which the compositor sends to every keyboard
//!   object of the client, and [`activation_token`] hands the latest to
//!   `xdg_activation_v1.get_activation_token` along with the dialog's surface. A dialog
//!   that will ask for one has to be [`open`]ed with `activation`, so the keyboard exists
//!   before the dialog gets the focus.
//!
//! Everything here runs on the GPUI main thread, where the display is used from. A compositor
//! without `zxdg_importer_v2` leaves the dialog a toplevel of its own, one without
//! `xdg_activation_v1` has no token to give, and a handle the compositor does not know (the
//! app's window is gone) makes the imported object inert.

use std::{cell::RefCell, ffi::c_void, ptr::NonNull};

use gpui::Window;
use raw_window_handle::{HasDisplayHandle, HasWindowHandle, RawDisplayHandle, RawWindowHandle};
use wayland_client::{
    Connection, Dispatch, EventQueue, Proxy, QueueHandle, WEnum,
    backend::{Backend, ObjectId},
    globals::{GlobalListContents, registry_queue_init},
    protocol::{
        wl_keyboard::{self, KeyState, WlKeyboard},
        wl_registry::WlRegistry,
        wl_seat::{self, Capability, WlSeat},
        wl_surface::WlSurface,
    },
};
use wayland_protocols::xdg::{
    activation::v1::client::{
        xdg_activation_token_v1::{self, XdgActivationTokenV1},
        xdg_activation_v1::XdgActivationV1,
    },
    foreign::zv2::client::{
        zxdg_imported_v2::{self, ZxdgImportedV2},
        zxdg_importer_v2::ZxdgImporterV2,
    },
};

/// The longest handle passed on. Compositors issue a few dozen bytes, and one that does not
/// fit a Wayland message (4096 bytes) ends the connection every dialog is on.
const MAX_HANDLE: usize = 1024;

/// The handle in a `wayland:HANDLE` window identifier. `None` for any other identifier (X11,
/// empty) and for a handle no compositor could have issued: one that is overlong, or holds a
/// NUL, which Wayland strings cannot.
pub fn handle_of(parent_window: &str) -> Option<&str> {
    let handle = parent_window.strip_prefix("wayland:")?;
    (!handle.is_empty() && handle.len() <= MAX_HANDLE && !handle.contains('\0')).then_some(handle)
}

/// What a dialog holds on our connection for as long as it lives: the imported parent, if it
/// has one. Dropping it, when the dialog's window is released, destroys the imported object
/// and runs the events our keyboard queued while the dialog was open.
pub struct Guard {
    imported: Option<ZxdgImportedV2>,
    connection: Connection,
}

impl Drop for Guard {
    fn drop(&mut self) {
        // The parent may have gone while the dialog was open: that is only worth a log line.
        let _ = PRIVATE.try_with(|slot| {
            if let Ok(mut slot) = slot.try_borrow_mut()
                && let Some(private) = slot.as_mut()
            {
                private.drain();
            }
        });
        if let Some(imported) = &self.imported {
            imported.destroy();
        }
        if let Err(e) = self.connection.flush() {
            log::debug!("cannot tell the compositor the dialog is gone: {e}");
        }
    }
}

/// Sets `window` up on our connection while it is being opened, before it is mapped: the
/// window `parent` names becomes its parent, and with `activation` the keyboard is followed
/// from the start, which [`activation_token`] needs. A parent that cannot be set (not a
/// Wayland window, no `zxdg_importer_v2`, an unknown handle) leaves the dialog a toplevel of
/// its own; the reason is logged. `None` when there is nothing to hold or no connection.
pub fn open(window: &Window, parent: Option<&str>, activation: bool) -> Option<Guard> {
    if parent.is_none() && !activation {
        return None;
    }
    with_private(window, "dialog not set up", |private, surface| {
        let imported = parent.and_then(|handle| {
            private
                .import(handle, surface)
                .inspect_err(|reason| log::debug!("dialog not parented: {reason}"))
                .ok()
        });
        Ok(Guard {
            imported,
            connection: private.connection.clone(),
        })
    })
}

/// An activation token for the app the user is about to start from `window`, issued for the
/// dialog's surface and the latest key press it has seen. `None` when the compositor cannot
/// issue one (no `xdg_activation_v1`, no keyboard input yet); the reason is logged.
pub fn activation_token(window: &Window) -> Option<String> {
    with_private(window, "no activation token", |private, surface| {
        private.token(surface)
    })
}

/// Drops our side of GPUI's connection, which has to happen while the connection is alive: the
/// next one is made when a dialog needs it, and nothing of ours may outlive its display.
pub fn forget() {
    PRIVATE.with_borrow_mut(Option::take);
}

/// Runs `job` on our connection, made if need be, with the `wl_surface` of `window`. A
/// failure is logged with `what`.
fn with_private<R>(
    window: &Window,
    what: &str,
    job: impl FnOnce(&mut Private, NonNull<c_void>) -> Result<R, String>,
) -> Option<R> {
    let result = raw_handles(window).and_then(|(surface, display)| {
        PRIVATE.with_borrow_mut(|slot| {
            if slot.as_ref().is_none_or(|p| p.display != display) {
                *slot = Some(Private::connect(display));
            }
            job(slot.as_mut().expect("just set"), surface)
        })
    });
    result
        .inspect_err(|reason| log::debug!("{what}: {reason}"))
        .ok()
}

/// The `wl_surface` and the `wl_display` of a GPUI window.
fn raw_handles(window: &Window) -> Result<(NonNull<c_void>, NonNull<c_void>), String> {
    // `Window::window_handle` is gpui's own, so the traits are named.
    let surface = HasWindowHandle::window_handle(window)
        .map_err(|e| format!("the window has no handle: {e}"))?;
    let display = HasDisplayHandle::display_handle(window)
        .map_err(|e| format!("the window has no display: {e}"))?;
    match (surface.as_raw(), display.as_raw()) {
        (RawWindowHandle::Wayland(surface), RawDisplayHandle::Wayland(display)) => {
            Ok((surface.surface, display.display))
        }
        _ => Err("not a Wayland window".to_owned()),
    }
}

thread_local! {
    /// Our side of GPUI's connection, made when the first dialog needs it. It lives as long
    /// as the GPUI main thread, like the display it wraps.
    static PRIVATE: RefCell<Option<Private>> = const { RefCell::new(None) };
}

/// A connection of ours on GPUI's display, with what the dialogs use bound on it.
struct Private {
    /// The `wl_display` this was made for.
    display: NonNull<c_void>,
    connection: Connection,
    queue: EventQueue<State>,
    state: State,
    /// `None` when the compositor has no `zxdg_importer_v2`, or the registry could not be read.
    importer: Option<ZxdgImporterV2>,
    activation: Option<XdgActivationV1>,
    seat: Option<WlSeat>,
}

impl Private {
    /// Wraps `display` and binds the globals. Failing leaves a connection without them, so
    /// the compositor is not asked again for every dialog.
    fn connect(display: NonNull<c_void>) -> Self {
        // SAFETY: `display` is the `wl_display` of a live GPUI window, as raw-window-handle
        // reports it, and GPUI owns it for the whole process; the wrapper is not the owner, so
        // it never disconnects. Everything made from it is used on the main thread only.
        let backend = unsafe { Backend::from_foreign_display(display.as_ptr().cast()) };
        let connection = Connection::from_backend(backend);
        let mut state = State::default();
        let (queue, importer, activation, seat) = match registry_queue_init::<State>(&connection) {
            Ok((globals, mut queue)) => {
                let qh = queue.handle();
                let importer = globals
                    .bind::<ZxdgImporterV2, _, _>(&qh, 1..=1, ())
                    .inspect_err(|e| {
                        log::debug!("no zxdg_importer_v2, dialogs stay unparented: {e}")
                    })
                    .ok();
                let activation = globals
                    .bind::<XdgActivationV1, _, _>(&qh, 1..=1, ())
                    .inspect_err(|e| log::debug!("no xdg_activation_v1, no activation tokens: {e}"))
                    .ok();
                let seat = globals
                    .bind::<WlSeat, _, _>(&qh, 1..=1, ())
                    .inspect_err(|e| log::debug!("no wl_seat, no activation tokens: {e}"))
                    .ok();
                // The seat announces its keyboard, and the handler asks for it.
                if seat.is_some()
                    && let Err(e) = queue.roundtrip(&mut state)
                {
                    log::debug!("cannot learn the seat's keyboard: {e}");
                }
                (queue, importer, activation, seat)
            }
            Err(e) => {
                log::debug!("cannot read the compositor's globals, no parent or token: {e}");
                (connection.new_event_queue(), None, None, None)
            }
        };
        if let Err(e) = connection.flush() {
            log::debug!("cannot send the first requests: {e}");
        }
        Self {
            display,
            connection,
            queue,
            state,
            importer,
            activation,
            seat,
        }
    }

    /// The `wl_surface` proxy of `surface`, a surface of this display.
    fn surface(&self, surface: NonNull<c_void>) -> Result<WlSurface, String> {
        // SAFETY: `surface` is the `wl_surface` of a window being used by the caller, a live
        // proxy of `display`, and the window outlives the call: the caller holds it by
        // reference.
        let id = unsafe { ObjectId::from_ptr(WlSurface::interface(), surface.as_ptr().cast()) }
            .map_err(|e| format!("not a wl_surface: {e}"))?;
        WlSurface::from_id(&self.connection, id).map_err(|e| format!("not a wl_surface: {e}"))
    }

    /// Imports `handle` and makes it the parent of `surface`.
    fn import(&mut self, handle: &str, surface: NonNull<c_void>) -> Result<ZxdgImportedV2, String> {
        self.drain();
        let importer = self
            .importer
            .as_ref()
            .ok_or("the compositor has no zxdg_importer_v2")?;
        let surface = self.surface(surface)?;
        let imported = importer.import_toplevel(handle.to_owned(), &self.queue.handle(), ());
        imported.set_parent_of(&surface);
        self.connection
            .flush()
            .map_err(|e| format!("cannot send the parent: {e}"))?;
        Ok(imported)
    }

    /// Asks the compositor for a token for `surface` and the latest key press, and waits for
    /// it: one roundtrip.
    fn token(&mut self, surface: NonNull<c_void>) -> Result<String, String> {
        self.drain();
        let activation = self
            .activation
            .as_ref()
            .ok_or("the compositor has no xdg_activation_v1")?;
        let seat = self.seat.as_ref().ok_or("the compositor has no wl_seat")?;
        let serial = self
            .state
            .serial
            .ok_or("the dialog has seen no key press")?;
        let surface = self.surface(surface)?;
        let request = activation.get_activation_token(&self.queue.handle(), ());
        request.set_serial(serial, seat);
        request.set_surface(&surface);
        request.commit();
        self.state.token = None;
        let waited = self.queue.roundtrip(&mut self.state);
        request.destroy();
        waited.map_err(|e| format!("the compositor did not answer: {e}"))?;
        self.connection
            .flush()
            .map_err(|e| format!("cannot send the request: {e}"))?;
        self.state
            .token
            .take()
            .filter(|token| !token.is_empty())
            .ok_or_else(|| "the compositor issued no token".to_owned())
    }

    /// Runs the events that arrived for our objects (GPUI's loop reads the socket for both).
    fn drain(&mut self) {
        if let Err(e) = self.queue.dispatch_pending(&mut self.state) {
            log::debug!("cannot dispatch the events of our objects: {e}");
        }
    }
}

/// What our queue dispatches to.
#[derive(Default)]
struct State {
    /// Our keyboard, once the seat has announced one.
    keyboard: Option<WlKeyboard>,
    /// The serial of the latest key press or keyboard enter.
    serial: Option<u32>,
    /// The token an `xdg_activation_token_v1` has just reported.
    token: Option<String>,
}

impl Dispatch<WlRegistry, GlobalListContents> for State {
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

impl Dispatch<ZxdgImporterV2, ()> for State {
    fn event(
        _: &mut Self,
        _: &ZxdgImporterV2,
        _: <ZxdgImporterV2 as Proxy>::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<ZxdgImportedV2, ()> for State {
    fn event(
        _: &mut Self,
        _: &ZxdgImportedV2,
        event: zxdg_imported_v2::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let zxdg_imported_v2::Event::Destroyed = event {
            // The compositor has dropped the relationship; the dialog is a toplevel of its own
            // from now on, and the object only waits for its `destroy`.
            log::debug!("the dialog's parent window is gone");
        }
    }
}

impl Dispatch<XdgActivationV1, ()> for State {
    fn event(
        _: &mut Self,
        _: &XdgActivationV1,
        _: <XdgActivationV1 as Proxy>::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<XdgActivationTokenV1, ()> for State {
    fn event(
        state: &mut Self,
        _: &XdgActivationTokenV1,
        event: xdg_activation_token_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let xdg_activation_token_v1::Event::Done { token } = event else {
            return;
        };
        state.token = Some(token);
    }
}

impl Dispatch<WlSeat, ()> for State {
    fn event(
        state: &mut Self,
        seat: &WlSeat,
        event: wl_seat::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let wl_seat::Event::Capabilities {
            capabilities: WEnum::Value(capabilities),
        } = event
            && capabilities.contains(Capability::Keyboard)
            && state.keyboard.is_none()
        {
            state.keyboard = Some(seat.get_keyboard(qh, ()));
        }
    }
}

impl Dispatch<WlKeyboard, ()> for State {
    fn event(
        state: &mut Self,
        _: &WlKeyboard,
        event: wl_keyboard::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wl_keyboard::Event::Enter { serial, .. } => state.serial = Some(serial),
            wl_keyboard::Event::Key {
                serial,
                state: WEnum::Value(KeyState::Pressed),
                ..
            } => state.serial = Some(serial),
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_wayland_identifier_yields_its_handle() {
        assert_eq!(handle_of("wayland:1234-abcd"), Some("1234-abcd"));
        assert_eq!(handle_of("wayland:a:b"), Some("a:b"));
    }

    #[test]
    fn other_identifiers_yield_nothing() {
        assert_eq!(handle_of(""), None);
        assert_eq!(handle_of("x11:4a00007"), None);
        assert_eq!(handle_of("wayland"), None);
        assert_eq!(handle_of("wayland:"), None);
        assert_eq!(handle_of("Wayland:1234"), None);
        assert_eq!(handle_of(" wayland:1234"), None);
    }

    #[test]
    fn an_overlong_handle_is_refused() {
        let longest = format!("wayland:{}", "a".repeat(MAX_HANDLE));
        assert!(handle_of(&longest).is_some());
        assert_eq!(handle_of(&format!("{longest}a")), None);
    }

    #[test]
    fn a_handle_with_a_nul_is_refused() {
        assert_eq!(handle_of("wayland:12\u{0}34"), None);
    }
}
