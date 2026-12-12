//! Gives memory back to the system once the last dialog is gone.
//!
//! The portal is idle nearly all of its life, but a dialog allocates a few MB (glyphs, layout,
//! GPU driver state) that glibc keeps in its arenas afterwards.

use std::time::Duration;

use gpui::App;

/// Trims the heap after the last window has been closed for a while. The delay lets the GPU
/// context (kept ten seconds after the last window, see the vendored `gpui_platform_linux`)
/// release its heap first, and merges bursts of closing dialogs into one trim.
pub fn trim_when_idle(cx: &mut App) {
    cx.on_window_closed(|cx, _| {
        if !cx.windows().is_empty() {
            return;
        }
        cx.spawn(async move |cx| {
            cx.background_executor()
                .timer(Duration::from_secs(12))
                .await;
            if cx.update(|cx| cx.windows().is_empty()) {
                // SAFETY: malloc_trim has no preconditions; it only returns free pages.
                unsafe { libc::malloc_trim(0) };
            }
        })
        .detach();
    })
    .detach();
}
