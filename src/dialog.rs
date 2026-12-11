//! Dialog windows: open one for a request, get its answer back, close it when the request
//! goes away.
//!
//! [`show`] opens a window whose root view gets a [`Reply`]. The view calls
//! [`Reply::send`] once with the answer, which also closes the window. Closing the window
//! any other way (Escape, the compositor's close) drops the view and with it the `Reply`,
//! which [`show`] reports as `None`, a cancel. When the request itself is dropped (the
//! frontend called `Close`), the window is closed.
//!
//! The layout is a skwir modal panel's (`crates/ui/src/modal.rs`, `form.rs`; Apache-2.0): the
//! panel ground, 12 px of padding at the desktop's text size, a title in the title size, the
//! sections 12 px apart, and a footer of outlined buttons, the answer last.

use std::sync::{Arc, Mutex};

use futures::channel::oneshot;
use gpui::{
    AnyElement, AnyWindowHandle, App, AppContext, Bounds, Context, Div, FocusHandle,
    InteractiveElement, IntoElement, KeyBinding, ParentElement, Render, SharedString, Styled,
    TitlebarOptions, Window, WindowBounds, WindowKind, WindowOptions, actions, div,
    layer_shell::{Anchor, KeyboardInteractivity, Layer, LayerShellOptions},
    px, size,
};

use crate::{APP_ID, bridge::Ui, theme::Theme};

actions!(portal_dialog, [Cancel, Confirm]);

/// Key context of every dialog's root element.
pub const KEY_CONTEXT: &str = "PortalDialog";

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
}

impl Options {
    pub fn new(title: impl Into<SharedString>, width: f32, height: f32) -> Self {
        Self {
            title: title.into(),
            width,
            height,
            resizable: false,
            overlay: false,
        }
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

/// Opens a dialog built by `build` and waits for its answer; `None` when it was cancelled
/// or could not be opened.
///
/// `parent_window` (`wayland:HANDLE` or `x11:XID`) is not used: GPUI cannot parent a window
/// to a foreign surface, so the dialog is a toplevel of its own with the `app_id`
/// [`APP_ID`], which compositors can float with a window rule.
pub async fn show<V, T>(
    ui: &Ui,
    options: Options,
    build: impl FnOnce(Reply<T>, &mut Window, &mut Context<V>) -> V + Send + 'static,
) -> Option<T>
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
        // Lengths are written at a 16 px rem; the window's rem follows the desktop's text
        // size (skwir's `Sizes::rem`), so the window grows or shrinks with it.
        let rem = Theme::get(cx).rem();
        let scale = rem / 16.0;
        let (width, height) = (options.width * scale, options.height * scale);
        let window_options = if options.overlay {
            overlay_window()
        } else {
            let bounds = Bounds::centered(None, size(px(width), px(height)), cx);
            WindowOptions {
                titlebar: Some(TitlebarOptions {
                    title: Some(options.title),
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
        let opening = cx.open_window(window_options, move |window, cx| {
            window.set_rem_size(px(rem));
            cx.new(|cx| build(Reply(Some(tx)), window, cx))
        });
        cx.spawn(async move |cx| {
            let opened = match opening.await {
                Ok(handle) => cx.update(|cx| {
                    let handle = AnyWindowHandle::from(handle);
                    let mut state = state.lock().unwrap_or_else(|e| e.into_inner());
                    if state.cancelled {
                        let _ = handle.update(cx, |_, window, _| window.remove_window());
                        return false;
                    }
                    state.window = Some(handle);
                    cx.activate(true);
                    true
                }),
                Err(e) => {
                    log::error!("cannot open a dialog window: {e}");
                    false
                }
            };
            let _ = opened_tx.send(opened);
        })
        .detach();
    });
    let opened = opened_rx.await.unwrap_or(false);
    if !opened {
        return None;
    }
    rx.await.ok()
}

/// A layer-shell surface anchored to all four edges with a zero size, which the protocol
/// reads as "fill the output"; the exclusive zone of -1 puts it over panels too.
fn overlay_window() -> WindowOptions {
    WindowOptions {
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
    div()
        .key_context(KEY_CONTEXT)
        .track_focus(focus)
        .size_full()
        .flex()
        .flex_col()
        .gap_3()
        .p_3()
        .bg(t.bg)
        .text_color(t.fg)
        .text_sm()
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
        .child(div().text_lg().text_color(t.fg).child(title.into()))
        .children(subtitle.map(|s| div().text_sm().text_color(t.muted).child(s)));
    div()
        .flex()
        .flex_none()
        .items_center()
        .gap_3()
        .children(icon)
        .child(text)
}

/// The middle of a dialog, taking the space between the header and the buttons.
pub fn body() -> Div {
    div().flex().flex_col().flex_1().min_h_0().gap_3()
}

/// The bottom row of buttons, aligned to the right.
pub fn footer(_t: &Theme) -> Div {
    div()
        .flex()
        .flex_none()
        .flex_wrap()
        .justify_end()
        .items_center()
        .gap_2()
}
