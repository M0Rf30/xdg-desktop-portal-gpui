//! Gives the display connection, and with it the GPU context, back once the last dialog is
//! gone.
//!
//! The portal is idle nearly all of its life, but a dialog leaves a lot behind: the Wayland
//! connection and the GPU context gpui builds on it (instance, device and driver state, tens
//! of MB), glyphs and layout, and heap that glibc keeps in its arenas. [`release_when_idle`]
//! puts gpui in its headless mode ([`gpui::WindowingRequest::Headless`]), which drops the
//! connection and the GPU context, [`GRACE`] after the last window closed, then trims the heap (also when a copy keeps the connection).
//! [`connect`] reverses it before the next dialog opens.
//!
//! The two must not overlap, because gpui rejects a mode switch while another is under way and
//! the release must not land between the reconnect and the window that needs it. A lock held
//! by [`connect`]'s caller until its window is open, and by the release for its whole run,
//! orders them.
//!
//! A selection a dialog copied belongs to the connection, so it would disappear with it: once
//! one was copied ([`copy`]), the connection stays for the rest of the process.

use std::{cell::Cell, sync::Arc, time::Duration};

use futures::lock::{Mutex, OwnedMutexGuard};
use gpui::{
    App, AsyncApp, ClipboardItem, ClipboardKind, Global, GraphicalEnvironment, WindowingRequest,
};

use crate::dialog;

/// How long the display stays connected after the last dialog closes, so dialogs that follow
/// each other soon share the connection and the GPU context.
const GRACE: Duration = Duration::from_secs(10);

/// What the release and the reconnect share.
#[derive(Default)]
struct State {
    /// Held while the windowing mode changes or a window is being opened.
    lock: Arc<Mutex<()>>,
    /// How many times the last window closed, so only the latest close's timer releases.
    closes: Cell<u64>,
    /// Whether a dialog copied something, which the connection has to outlive.
    copied: Cell<bool>,
}

impl Global for State {}

/// Proof that gpui is connected to the display and stays so until it is dropped: hold it until
/// the window that needs the connection is open.
pub struct Connected(#[allow(dead_code)] OwnedMutexGuard<()>);

/// Connects gpui to the display if [`release_when_idle`] disconnected it, which only a
/// failing compositor connection can make an error.
pub async fn connect(cx: &AsyncApp) -> Result<Connected, String> {
    let lock = cx.update(|cx| cx.default_global::<State>().lock.clone());
    let guard = lock.lock_owned().await;
    let request = cx.update(|cx| {
        cx.graphical_environment().is_none().then(|| {
            cx.request_windowing(WindowingRequest::Windowed(GraphicalEnvironment::detect()))
        })
    });
    if let Some(connecting) = request {
        connecting
            .await
            .map_err(|e| format!("cannot connect to the display: {e:#}"))?;
    }
    Ok(Connected(guard))
}

/// Writes `item` to the clipboard and keeps the display connection from now on.
pub fn copy(item: ClipboardItem, cx: &mut App) {
    cx.default_global::<State>().copied.set(true);
    cx.write_clipboard(ClipboardKind::Standard, item);
}

/// Releases the display and trims the heap [`GRACE`] after the last window closes; call once
/// at startup, with the display connected.
pub fn release_when_idle(cx: &mut App) {
    cx.on_window_closed(|cx, _| schedule_release(cx)).detach();
}

/// Arms the release timer when no window is open. [`release_when_idle`] does so on every
/// close; a dialog that never got a window (it failed to open, or its request was cancelled
/// first) has no close to do it, so it calls this.
pub fn schedule_release(cx: &mut App) {
    if !cx.windows().is_empty() {
        return;
    }
    let state = cx.default_global::<State>();
    let close = state.closes.get() + 1;
    state.closes.set(close);
    cx.spawn(async move |cx| {
        cx.background_executor().timer(GRACE).await;
        let lock = cx.update(|cx| cx.default_global::<State>().lock.clone());
        let _guard = lock.lock().await;
        let (idle, releasing) = cx.update(|cx| {
            let windowless = cx.windows().is_empty();
            let connected = cx.graphical_environment().is_some();
            let state = cx.default_global::<State>();
            let idle = state.closes.get() == close && windowless;
            let release = idle && connected && !state.copied.get();
            let releasing = release.then(|| {
                dialog::forget_display();
                cx.request_windowing(WindowingRequest::Headless)
            });
            (idle, releasing)
        });
        if let Some(releasing) = releasing
            && let Err(e) = releasing.await
        {
            log::warn!("cannot release the display: {e:#}");
        }
        if idle {
            // SAFETY: malloc_trim has no preconditions; it only returns free pages.
            unsafe { libc::malloc_trim(0) };
        }
    })
    .detach();
}
