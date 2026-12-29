//! Dialog windows: open one for a request, get its answer back, close it when the request
//! goes away.
//!
//! [`show`] opens a window whose root view gets a [`Reply`]. The view calls
//! [`Reply::send`] once with the answer, which also closes the window. Closing the window
//! any other way (Escape, the compositor's close) drops the view and with it the `Reply`,
//! which [`show`] reports as `Ok(None)`, a cancel. A window that cannot be opened is an
//! [`Unavailable`] error, which [`answered`] turns into the request's failure. When the
//! request itself is dropped (the frontend called `Close`), the window is closed.
//!
//! [`Options::parent`] takes the portal's `parent_window` and, when it names a Wayland
//! toplevel, parents the dialog to it. A dialog that [`Options::activation`] marks can ask
//! for an XDG activation token with [`activation_token`] (see [`wayland`] for both).
//!
//! The layout is a Zed modal's: the elevated ground inside a hairline border (the window has
//! no shadow or rounded corners to give, the compositor draws its own), 12 px of padding at
//! the desktop's text size, a 16 px title, the sections 12 px apart, and a footer under a
//! divider that runs edge to edge, the buttons outlined or tinted, the answer last.

mod wayland;

pub use wayland::activation_token;

use std::{
    fmt,
    sync::{Arc, Mutex},
};

use futures::channel::oneshot;
use gpui::{
    AnyElement, AnyWindowHandle, App, AppContext, Bounds, Context, DisplayId, Div, FocusHandle,
    InteractiveElement, IntoElement, KeyBinding, ParentElement, Render, SharedString, Stateful,
    StatefulInteractiveElement, Styled, TitlebarOptions, Window, WindowBounds, WindowHandle,
    WindowKind, WindowOptions, actions, div,
    layer_shell::{Anchor, KeyboardInteractivity, Layer, LayerShellOptions},
    prelude::FluentBuilder,
    px, rems, size,
};

use uuid::Uuid;

use crate::{
    APP_ID,
    bridge::Ui,
    memory,
    request::{self, Response},
    theme::Theme,
    widgets::Mirrored,
};

actions!(portal_dialog, [Cancel, Confirm]);

/// Key context of every dialog's root element.
pub const KEY_CONTEXT: &str = "PortalDialog";

/// Lets go of what the dialogs hold on gpui's Wayland connection, before the connection is
/// dropped ([`crate::memory`]): a later connection may reuse the address of this one.
pub fn forget_display() {
    wayland::forget();
}

/// Escape cancels and Enter confirms in every dialog; call once at startup.
pub fn bind_keys(cx: &mut App) {
    cx.bind_keys([
        KeyBinding::new("escape", Cancel, Some(KEY_CONTEXT)),
        KeyBinding::new("enter", Confirm, Some(KEY_CONTEXT)),
    ]);
}

/// The answer channel handed to a dialog's view.
pub struct Reply<T>(Option<oneshot::Sender<T>>);

impl<T> Reply<T> {
    /// A reply with no window behind it, and the receiver of its answer, for view tests.
    #[cfg(test)]
    pub fn detached() -> (Self, oneshot::Receiver<T>) {
        let (tx, rx) = oneshot::channel();
        (Self(Some(tx)), rx)
    }

    /// Sends the answer and closes the window. Later calls do nothing.
    pub fn send(&mut self, value: T, window: &mut Window) {
        if let Some(tx) = self.0.take() {
            let _ = tx.send(value);
        }
        window.remove_window();
    }

    /// Closes the window without an answer: the request is cancelled.
    pub fn cancel(&mut self, window: &mut Window) {
        self.0 = None;
        window.remove_window();
    }
}

/// How the window is opened.
pub struct Options {
    pub title: SharedString,
    pub width: f32,
    pub height: f32,
    pub resizable: bool,
    /// Cover the whole output instead of opening a titled window.
    pub overlay: bool,
    /// The connector of the output an overlay covers; `None` leaves the choice to the
    /// compositor (its focused output).
    pub overlay_output: Option<String>,
    /// The xdg-foreign handle of the window the dialog belongs to.
    parent: Option<String>,
    /// Whether the dialog will ask for an activation token.
    activation: bool,
}

impl Options {
    pub fn new(title: impl Into<SharedString>, width: f32, height: f32) -> Self {
        Self {
            title: title.into(),
            width,
            height,
            resizable: false,
            overlay: false,
            overlay_output: None,
            parent: None,
            activation: false,
        }
    }

    /// Makes the dialog able to [`activation_token`]: its connection has to be ready before the
    /// window gets the focus.
    pub fn activation(mut self) -> Self {
        self.activation = true;
        self
    }

    /// Makes the dialog a child of the app's window named by the portal's `parent_window`
    /// argument. Only `wayland:HANDLE` identifiers are used: an empty one, an X11 window
    /// (`x11:XID`, which no Wayland compositor can relate a surface to) and anything else
    /// leave the dialog unparented, as does a compositor without `xdg-foreign` or an overlay.
    pub fn parent(mut self, parent_window: &str) -> Self {
        self.parent = wayland::handle_of(parent_window).map(str::to_owned);
        if self.parent.is_none() && !parent_window.is_empty() {
            log::debug!("window identifier {parent_window:?} cannot parent a dialog");
        }
        self
    }

    pub fn resizable(mut self) -> Self {
        self.resizable = true;
        self
    }

    /// Opens the window as an overlay-layer surface covering the focused output, above
    /// every other window and the panels, with exclusive keyboard focus. The title and size
    /// are ignored: the compositor sizes it.
    pub fn overlay(mut self) -> Self {
        self.overlay = true;
        self
    }

    /// Like [`Options::overlay`], on the output with this connector name (`DP-1`). Where no
    /// output of that name is known the compositor chooses, as for [`Options::overlay`].
    pub fn overlay_on(mut self, connector: impl Into<String>) -> Self {
        self.overlay = true;
        self.overlay_output = Some(connector.into());
        self
    }
}

/// Where a dialog window is in its life, shared between the request and the main thread.
#[derive(Default)]
struct Lifecycle {
    /// The request went away, possibly before the window existed.
    cancelled: bool,
    window: Option<AnyWindowHandle>,
}

/// Closes the window when dropped, so a cancelled request takes its dialog with it. Created
/// before the window is opened: if the request is dropped while the open job is still in
/// flight, the job sees `cancelled` and closes the window itself.
struct CloseOnDrop {
    ui: Ui,
    state: Arc<Mutex<Lifecycle>>,
}

impl Drop for CloseOnDrop {
    fn drop(&mut self) {
        let window = {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            state.cancelled = true;
            state.window
        };
        if let Some(window) = window {
            self.ui.run(move |cx| {
                // Already closed when the user answered.
                let _ = window.update(cx, |_, window, _| window.remove_window());
            });
        }
    }
}

/// The window of a dialog could not be opened; the reason is the display's.
#[derive(Debug)]
pub struct Unavailable(String);

impl fmt::Display for Unavailable {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "cannot open a dialog window: {}", self.0)
    }
}

impl std::error::Error for Unavailable {}

impl From<Unavailable> for std::io::Error {
    fn from(e: Unavailable) -> Self {
        Self::other(e)
    }
}

/// What a request method does with the outcome of [`show`]: the answer to go on with, or the
/// response to return instead. A cancel is [`request::cancelled`]; a window that could not be
/// opened is logged and answered with [`request::failed`], so the app is told rather than
/// left believing the user declined.
pub fn answered<T>(outcome: Result<Option<T>, Unavailable>) -> Result<T, Response> {
    match outcome {
        Ok(Some(answer)) => Ok(answer),
        Ok(None) => Err(request::cancelled()),
        Err(e) => {
            log::warn!("{e}");
            Err(request::failed())
        }
    }
}

/// Opens a dialog built by `build` and waits for its answer: `Ok(Some(answer))` when the user
/// answered, `Ok(None)` when they cancelled or the request was closed, and an error when the
/// window could not be opened, which is no answer at all.
///
/// The window is a toplevel with the `app_id` [`APP_ID`], which compositors can float with a
/// window rule, or a child of the app's window when `options` carry a parent
/// ([`Options::parent`]).
pub async fn show<V, T>(
    ui: &Ui,
    options: Options,
    build: impl FnOnce(Reply<T>, &mut Window, &mut Context<V>) -> V + Send + 'static,
) -> Result<Option<T>, Unavailable>
where
    V: Render + 'static,
    T: Send + 'static,
{
    let (tx, rx) = oneshot::channel();
    let state = Arc::new(Mutex::new(Lifecycle::default()));
    let _close = CloseOnDrop {
        ui: ui.clone(),
        state: state.clone(),
    };
    let (opened_tx, opened_rx) = oneshot::channel();
    ui.run(move |cx| {
        cx.spawn(async move |cx| {
            // The display may have been released since the last dialog; the connection is
            // needed to size and place the window, and held until the window is open.
            let connected = match memory::connect(cx).await {
                Ok(connected) => connected,
                Err(e) => {
                    let _ = opened_tx.send(Err(e));
                    return;
                }
            };
            // Closed while the display was reconnecting: no window, no GPU work for it.
            let cancelled = state.lock().unwrap_or_else(|e| e.into_inner()).cancelled;
            if cancelled {
                drop(connected);
                // No window will close to arm the release of the reconnected display.
                cx.update(memory::schedule_release);
                let _ = opened_tx.send(Ok(()));
                return;
            }
            let opening = cx.update(|cx| open_window(options, tx, build, cx));
            let opened = match opening.await {
                Ok(handle) => cx.update(|cx| {
                    let handle = AnyWindowHandle::from(handle);
                    let mut state = state.lock().unwrap_or_else(|e| e.into_inner());
                    if state.cancelled {
                        let _ = handle.update(cx, |_, window, _| window.remove_window());
                        // The view is dropped with the window: a cancel.
                        return Ok(());
                    }
                    state.window = Some(handle);
                    cx.activate(true);
                    Ok(())
                }),
                Err(e) => {
                    // No window to close later, so arm the release of the display here.
                    cx.update(memory::schedule_release);
                    Err(format!("{e:#}"))
                }
            };
            drop(connected);
            let _ = opened_tx.send(opened);
        })
        .detach();
    });
    opened_rx
        .await
        .unwrap_or_else(|_| Err("the interface is gone".to_owned()))
        .map_err(Unavailable)?;
    // A view dropped without an answer is a cancel.
    Ok(rx.await.ok())
}

/// Logical pixels left free on each side of the display around a dialog.
const SCREEN_MARGIN: f32 = 32.0;

/// The smallest size a dialog is clamped to, however small the display reports itself.
const MIN_CLAMP: (f32, f32) = (320.0, 200.0);

/// The longest window title sent, in bytes. Apps choose titles, a Wayland message is at most
/// 4096 bytes, and the compositor ends the whole connection over a longer one.
const MAX_TITLE: usize = 1024;

/// `title` cut to [`MAX_TITLE`] bytes, between two characters.
fn clip_title(title: SharedString) -> SharedString {
    if title.len() <= MAX_TITLE {
        return title;
    }
    title[..title.floor_char_boundary(MAX_TITLE)]
        .to_owned()
        .into()
}

/// Starts opening the window of a dialog, which appears asynchronously. The display has to be
/// connected, for the size of the text and the places of the displays.
fn open_window<V, T>(
    options: Options,
    tx: oneshot::Sender<T>,
    build: impl FnOnce(Reply<T>, &mut Window, &mut Context<V>) -> V + 'static,
    cx: &mut App,
) -> gpui::Task<gpui::Result<WindowHandle<V>>>
where
    V: Render + 'static,
    T: 'static,
{
    // Lengths are written at a 16 px rem; the window's rem follows the desktop's text
    // size (skwir's `Sizes::rem`), so the window grows or shrinks with it.
    let rem = Theme::get(cx).rem();
    let scale = rem / 16.0;
    let (width, height) = (options.width * scale, options.height * scale);
    // Only a titled window is an xdg toplevel a parent can be set on.
    let parent = options.parent.filter(|_| !options.overlay);
    let activation = options.activation;
    let window_options = if options.overlay {
        overlay_window(options.overlay_output.as_deref(), cx)
    } else {
        // The size is capped to the display's usable area less a margin, so a dialog never
        // outgrows the screen; bodies scroll and the footer stays in view.
        let (max_w, max_h) = cx
            .primary_display()
            .map(|d| {
                let usable = d.visible_bounds().size;
                (
                    (f32::from(usable.width) - 2.0 * SCREEN_MARGIN).max(MIN_CLAMP.0),
                    (f32::from(usable.height) - 2.0 * SCREEN_MARGIN).max(MIN_CLAMP.1),
                )
            })
            .unwrap_or((f32::MAX, f32::MAX));
        let (width, height) = (width.min(max_w), height.min(max_h));
        let bounds = Bounds::centered(None, size(px(width), px(height)), cx);
        WindowOptions {
            titlebar: Some(TitlebarOptions {
                title: Some(clip_title(options.title)),
                ..Default::default()
            }),
            window_bounds: Some(WindowBounds::Windowed(bounds)),
            window_min_size: Some(size(
                px(width.min(360.0 * scale)),
                px(height.min(200.0 * scale)),
            )),
            kind: WindowKind::Normal,
            is_resizable: options.resizable,
            is_minimizable: false,
            focus: true,
            show: true,
            app_id: Some(APP_ID.into()),
            ..Default::default()
        }
    };
    // The window appears asynchronously.
    cx.open_window(window_options, move |window, cx| {
        window.set_rem_size(px(rem));
        // Before the first frame: a tiling compositor floats a transient when it maps it.
        let guard = wayland::open(window, parent.as_deref(), activation);
        let view = cx.new(|cx| build(Reply(Some(tx)), window, cx));
        if let Some(guard) = guard {
            // The window's root view is released when the window closes.
            cx.observe_release(&view, move |_, _| drop(guard)).detach();
        }
        view
    })
}

/// The id of the display gpui knows by the connector `name`. gpui's Wayland platform
/// identifies a display by a version 5 UUID of its output name in the DNS namespace
/// (`WaylandDisplay::uuid` in `gpui_platform_linux-0.3.0/src/linux/wayland/display.rs`), so
/// that is what is compared.
fn display_named(name: &str, cx: &App) -> Option<DisplayId> {
    let wanted = Uuid::new_v5(&Uuid::NAMESPACE_DNS, name.as_bytes());
    cx.displays()
        .into_iter()
        .find(|display| display.uuid().is_ok_and(|uuid| uuid == wanted))
        .map(|display| display.id())
}

/// A layer-shell surface anchored to all four edges with a zero size, which the protocol
/// reads as "fill the output"; the exclusive zone of -1 puts it over panels too. It covers
/// the output called `output` when there is one, else the compositor's pick.
fn overlay_window(output: Option<&str>, cx: &App) -> WindowOptions {
    WindowOptions {
        display_id: output.and_then(|name| display_named(name, cx)),
        titlebar: None,
        window_bounds: Some(WindowBounds::Windowed(Bounds::default())),
        kind: WindowKind::LayerShell(LayerShellOptions {
            namespace: APP_ID.into(),
            layer: Layer::Overlay,
            anchor: Anchor::TOP | Anchor::BOTTOM | Anchor::LEFT | Anchor::RIGHT,
            exclusive_zone: Some(px(-1.0)),
            keyboard_interactivity: KeyboardInteractivity::Exclusive,
            ..Default::default()
        }),
        focus: true,
        show: true,
        app_id: Some(APP_ID.into()),
        ..Default::default()
    }
}

// Layout shared by every dialog

/// The root of a dialog: the panel's ground, focus tracking and the dialog key context, in
/// the desktop's interface font. Attach `on_action(Cancel)` / `on_action(Confirm)` handlers
/// to it. It pads and spaces what it holds (skwir's panel: `p_3`, `gap_3`), so the header,
/// body and footer carry no padding of their own.
pub fn root(focus: &FocusHandle, t: &Theme) -> Div {
    // Text starts at the right in a right-to-left language.
    let rtl = crate::i18n::rtl();
    div()
        .key_context(KEY_CONTEXT)
        .track_focus(focus)
        .size_full()
        .flex()
        .flex_col()
        .gap_3()
        .p_3()
        .bg(t.bg)
        .border_1()
        .border_color(t.border_variant)
        .text_color(t.fg)
        .text_sm()
        .when(rtl, |d| d.text_right())
        .font_family(t.font_family())
}

/// The top of a dialog: an optional icon, a title and an optional explanation.
pub fn header(
    icon: Option<AnyElement>,
    title: impl Into<SharedString>,
    subtitle: Option<SharedString>,
    t: &Theme,
) -> impl IntoElement {
    let text = div()
        .flex()
        .flex_col()
        .gap_1()
        .min_w_0()
        .child(div().text_base().text_color(t.fg).child(title.into()))
        .children(subtitle.map(|s| div().text_sm().text_color(t.muted).child(s)));
    div()
        .flex()
        .mirrored()
        .flex_none()
        .items_center()
        .gap_3()
        .children(icon)
        .child(text)
}

/// The middle of a dialog, taking the space between the header and the buttons, scrolling
/// when it does not fit.
pub fn body() -> Stateful<Div> {
    // Scrolls when the window is smaller than its content (a clamped or compositor-imposed
    // size), so the footer's buttons are never pushed out of view.
    div()
        .id("dialog-body")
        .flex()
        .flex_col()
        .flex_1()
        .min_h_0()
        .gap_3()
        .overflow_y_scroll()
}

/// The bottom row of buttons, aligned to the right (the left, the answer first, in a
/// right-to-left language), under a divider that runs to the
/// dialog's edges (Zed's modal footer: 8 px of padding, a variant border above).
pub fn footer(t: &Theme) -> Div {
    div()
        .flex()
        .mirrored()
        .flex_none()
        .flex_wrap()
        .justify_trailing()
        .items_center()
        .gap_2()
        .mx(rems(-0.75))
        .mb(rems(-0.75))
        .px(rems(0.75))
        .py_2()
        .border_t_1()
        .border_color(t.border_variant)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_answer_goes_on() {
        assert!(matches!(answered(Ok(Some(7))), Ok(7)));
    }

    #[test]
    fn a_cancel_is_response_one() {
        let Err((code, results)) = answered::<u8>(Ok(None)) else {
            panic!("a cancel carries no answer");
        };
        assert_eq!(code, request::CANCELLED);
        assert!(results.is_empty());
    }

    #[test]
    fn a_window_that_cannot_open_is_response_two() {
        let unavailable = Unavailable("no display".to_owned());
        assert_eq!(
            unavailable.to_string(),
            "cannot open a dialog window: no display"
        );
        let Err((code, results)) = answered::<u8>(Err(unavailable)) else {
            panic!("a failure carries no answer");
        };
        assert_eq!(code, request::OTHER);
        assert!(results.is_empty());
    }

    #[test]
    fn a_failure_reaches_io_callers_with_its_reason() {
        let e = std::io::Error::from(Unavailable("no display".to_owned()));
        assert!(e.to_string().contains("no display"));
    }

    #[test]
    fn a_long_title_is_cut_between_characters() {
        assert_eq!(&*clip_title("Open".into()), "Open");
        // Two bytes a letter after one of one: the limit falls inside a letter.
        let long = format!("a{}", "é".repeat(4000));
        let cut = clip_title(long.clone().into());
        assert_eq!(cut.len(), MAX_TITLE - 1);
        assert!(long.starts_with(&*cut));
    }

    #[test]
    fn only_wayland_identifiers_parent_a_dialog() {
        let options = Options::new("t", 1.0, 1.0);
        assert_eq!(options.parent("wayland:abc").parent.as_deref(), Some("abc"));
        for other in ["", "x11:4a00007", "wayland:"] {
            assert_eq!(Options::new("t", 1.0, 1.0).parent(other).parent, None);
        }
    }
}
