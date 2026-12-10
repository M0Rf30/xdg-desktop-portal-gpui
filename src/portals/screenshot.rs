//! `org.freedesktop.impl.portal.Screenshot`: screenshots and the colour picker.
//!
//! niri implements GNOME's private `org.gnome.Shell.Screenshot` API: `Screenshot` saves the
//! picture in niri's own screenshot folder and says where, and `PickColor` runs niri's own
//! on-screen picker. This backend only adds the interactive dialog (pointer, delay) in front
//! of that. The frontend (impl version 2) has already asked for the user's permission before
//! a non-interactive request reaches us, so those capture straight away.

use std::{collections::HashMap, os::unix::ffi::OsStrExt, path::Path, time::Duration};

use gpui::{
    Context, FocusHandle, InteractiveElement, IntoElement, ParentElement, Render, SharedString,
    StatefulInteractiveElement, Styled, Window, div, prelude::FluentBuilder, px,
};
use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, percent_encode};
use zbus::{Connection, OwnedObjectPath, OwnedVariant, Variant, proxy};

use crate::{
    bridge::{Ui, unblock},
    desktop,
    dialog::{self, Cancel, Confirm, Reply},
    request::{self, Response, Results},
    theme::Theme,
    widgets::{self, Kind},
};

/// Longest delay the dialog offers, in seconds.
const MAX_DELAY: u32 = 30;

/// Time the compositor needs to take the closed dialog off the screen, so it is not in the
/// picture.
const DIALOG_GONE: Duration = Duration::from_millis(500);

/// niri's GNOME-compatible screenshot service.
#[proxy(
    interface = "org.gnome.Shell.Screenshot",
    default_service = "org.gnome.Shell.Screenshot",
    default_path = "/org/gnome/Shell/Screenshot"
)]
trait Shell {
    /// Saves a picture of the screen; returns whether it worked and the file it wrote.
    fn screenshot(
        &self,
        include_cursor: bool,
        flash: bool,
        filename: &str,
    ) -> zbus::Result<(bool, String)>;

    /// Lets the user click a pixel; the result holds `color` as `(ddd)`.
    fn pick_color(&self) -> zbus::Result<HashMap<String, OwnedVariant>>;
}

/// Waits `duration` without blocking the bus executor.
pub(super) async fn sleep(duration: Duration) {
    unblock(move || std::thread::sleep(duration)).await;
}

pub struct Portal {
    ui: Ui,
}

impl Portal {
    pub fn new(ui: Ui) -> Self {
        Self { ui }
    }
}

fn flag(options: &HashMap<String, OwnedVariant>, key: &str) -> Option<bool> {
    options
        .get(key)
        .and_then(|v| bool::try_from(v.try_clone().ok()?).ok())
}

/// `file://` URI of `path`: everything but unreserved characters and `/` is escaped.
fn file_uri(path: &Path) -> String {
    const PATH: &AsciiSet = &NON_ALPHANUMERIC
        .remove(b'/')
        .remove(b'-')
        .remove(b'_')
        .remove(b'.')
        .remove(b'~');
    format!(
        "file://{}",
        percent_encode(path.as_os_str().as_bytes(), PATH)
    )
}

/// Takes the picture and answers the request with its `file://` URI.
async fn capture(connection: &Connection, pointer: bool) -> Response {
    let shell = match ShellProxy::new(connection).await {
        Ok(shell) => shell,
        Err(e) => {
            log::warn!("cannot reach the screenshot service: {e}");
            return request::failed();
        }
    };
    match shell.screenshot(pointer, false, "").await {
        Ok((true, path)) if !path.is_empty() => {
            let mut results = Results::new();
            results.insert(
                "uri".into(),
                Variant::from(file_uri(Path::new(&path)))
                    .try_into()
                    .expect("a string"),
            );
            (request::SUCCESS, results)
        }
        Ok(_) => {
            log::warn!("the compositor took no screenshot");
            request::failed()
        }
        Err(e) => {
            log::warn!("screenshot failed: {e}");
            request::failed()
        }
    }
}

#[zbus::interface(name = "org.freedesktop.impl.portal.Screenshot")]
impl Portal {
    #[zbus(property, name = "version")]
    fn version(&self) -> u32 {
        2
    }

    async fn screenshot(
        &self,
        #[zbus(connection)] connection: &Connection,
        handle: OwnedObjectPath,
        app_id: String,
        _parent_window: String,
        options: HashMap<String, OwnedVariant>,
    ) -> Response {
        let interactive = flag(&options, "interactive").unwrap_or(false);
        let ui = self.ui.clone();
        let shell_connection = connection.clone();
        let work = async move {
            let mut pointer = false;
            if interactive {
                let requester = if app_id.is_empty() {
                    None
                } else {
                    let id = app_id.clone();
                    Some(unblock(move || desktop::app_info(&id).name).await)
                };
                let choice = dialog::show(
                    &ui,
                    dialog::Options::new(
                        rust_i18n::t!("screenshot.title").into_owned(),
                        420.0,
                        340.0,
                    ),
                    move |reply, window, cx| Dialog::new(requester, reply, window, cx),
                )
                .await;
                let Some(Capture {
                    pointer: wanted,
                    delay,
                }) = choice
                else {
                    return request::cancelled();
                };
                pointer = wanted;
                sleep(DIALOG_GONE + Duration::from_secs(delay.into())).await;
            }
            capture(&shell_connection, pointer).await
        };
        request::run(connection, handle, work).await
    }

    async fn pick_color(
        &self,
        #[zbus(connection)] connection: &Connection,
        handle: OwnedObjectPath,
        _app_id: String,
        _parent_window: String,
        _options: HashMap<String, OwnedVariant>,
    ) -> Response {
        let shell_connection = connection.clone();
        let work = async move {
            let shell = match ShellProxy::new(&shell_connection).await {
                Ok(shell) => shell,
                Err(e) => {
                    log::warn!("cannot reach the colour picker: {e}");
                    return request::failed();
                }
            };
            match shell.pick_color().await {
                Ok(mut picked) => match picked.remove("color") {
                    Some(color) => {
                        let mut results = Results::new();
                        results.insert("color".into(), color);
                        (request::SUCCESS, results)
                    }
                    None => {
                        log::warn!("the colour picker returned no colour");
                        request::failed()
                    }
                },
                Err(e) => {
                    log::info!("no colour picked: {e}");
                    if e.to_string().to_lowercase().contains("cancel") {
                        request::cancelled()
                    } else {
                        request::failed()
                    }
                }
            }
        };
        request::run(connection, handle, work).await
    }
}

// The dialog

/// What the user asked for.
struct Capture {
    pointer: bool,
    /// Seconds to wait before the picture.
    delay: u32,
}

struct Dialog {
    focus: FocusHandle,
    requester: Option<String>,
    pointer: bool,
    delay: u32,
    reply: Reply<Capture>,
}

impl Dialog {
    fn new(
        requester: Option<String>,
        reply: Reply<Capture>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let focus = cx.focus_handle();
        window.focus(&focus, cx);
        Self {
            focus,
            requester,
            pointer: false,
            delay: 0,
            reply,
        }
    }

    fn confirm(&mut self, window: &mut Window) {
        let capture = Capture {
            pointer: self.pointer,
            delay: self.delay,
        };
        self.reply.send(capture, window);
    }

    fn delay_text(&self) -> SharedString {
        match self.delay {
            0 => rust_i18n::t!("screenshot.no_delay").into_owned().into(),
            n => rust_i18n::t!("screenshot.seconds", n = n)
                .into_owned()
                .into(),
        }
    }
}

/// One line of the dialog: a title and an explanation on the left, a control on the right.
fn setting(title: &str, detail: &str, control: impl IntoElement, t: &Theme) -> impl IntoElement {
    div()
        .flex()
        .items_center()
        .justify_between()
        .gap_3()
        .px_3()
        .py_3()
        .rounded_md()
        .bg(t.surface)
        .border_1()
        .border_color(t.border)
        .child(
            div()
                .flex()
                .flex_col()
                .min_w_0()
                .child(div().text_sm().text_color(t.fg).child(title.to_string()))
                .child(
                    div()
                        .map(widgets::small)
                        .text_color(t.muted)
                        .child(detail.to_string()),
                ),
        )
        .child(control)
}

impl Render for Dialog {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = Theme::get(cx);
        let subtitle = match &self.requester {
            Some(name) => rust_i18n::t!("screenshot.subtitle_app", app = name).into_owned(),
            None => rust_i18n::t!("screenshot.subtitle").into_owned(),
        };

        let pointer =
            widgets::switch("pointer", self.pointer, &t).on_click(cx.listener(|this, _, _, cx| {
                this.pointer = !this.pointer;
                cx.notify();
            }));

        let step = |id: &'static str, icon: &'static str, enabled: bool, t: &Theme| {
            div()
                .id(id)
                .flex()
                .flex_none()
                .items_center()
                .justify_center()
                .size(px(28.0))
                .rounded_md()
                .bg(t.surface_2)
                .opacity(if enabled { 1.0 } else { 0.45 })
                .when(enabled, |s| s.cursor_pointer())
                .child(widgets::icon(icon, 14.0, t.fg))
        };
        let delay = div()
            .flex()
            .items_center()
            .gap_2()
            .child(
                step("less", "screenshot-minus", self.delay > 0, &t).on_click(cx.listener(
                    |this, _, _, cx| {
                        this.delay = this.delay.saturating_sub(1);
                        cx.notify();
                    },
                )),
            )
            .child(
                div()
                    .w(px(52.0))
                    .flex()
                    .justify_center()
                    .text_sm()
                    .text_color(t.fg)
                    .child(self.delay_text()),
            )
            .child(
                step("more", "screenshot-plus", self.delay < MAX_DELAY, &t).on_click(cx.listener(
                    |this, _, _, cx| {
                        this.delay = (this.delay + 1).min(MAX_DELAY);
                        cx.notify();
                    },
                )),
            );

        dialog::root(&self.focus, &t)
            .on_action(cx.listener(|this, _: &Cancel, window, _| this.reply.cancel(window)))
            .on_action(cx.listener(|this, _: &Confirm, window, _| this.confirm(window)))
            .child(dialog::header(
                Some(widgets::icon("screenshot-camera", 28.0, t.accent).into_any_element()),
                rust_i18n::t!("screenshot.title").into_owned(),
                Some(subtitle.into()),
                &t,
            ))
            .child(
                dialog::body()
                    .child(setting(
                        &rust_i18n::t!("screenshot.screen"),
                        &rust_i18n::t!("screenshot.screen_detail"),
                        widgets::note(rust_i18n::t!("screenshot.entire_screen").into_owned(), &t),
                        &t,
                    ))
                    .child(setting(
                        &rust_i18n::t!("screenshot.pointer"),
                        &rust_i18n::t!("screenshot.pointer_detail"),
                        pointer,
                        &t,
                    ))
                    .child(setting(
                        &rust_i18n::t!("screenshot.delay"),
                        &rust_i18n::t!("screenshot.delay_detail"),
                        delay,
                        &t,
                    )),
            )
            .child(
                dialog::footer(&t)
                    .child(
                        widgets::button(
                            "cancel",
                            rust_i18n::t!("common.cancel").into_owned(),
                            Kind::Secondary,
                            false,
                            &t,
                        )
                        .on_click(cx.listener(|this, _, window, _| this.reply.cancel(window))),
                    )
                    .child(
                        widgets::button(
                            "capture",
                            rust_i18n::t!("screenshot.capture").into_owned(),
                            Kind::Primary,
                            false,
                            &t,
                        )
                        .on_click(cx.listener(|this, _, window, _| this.confirm(window))),
                    ),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_uri_escapes_what_a_uri_cannot_hold() {
        assert_eq!(
            file_uri(Path::new(
                "/home/a b/Screenshot from 2026-12-10 23-53-30.png"
            )),
            "file:///home/a%20b/Screenshot%20from%202026-12-10%2023-53-30.png"
        );
        assert_eq!(
            file_uri(Path::new("/tmp/été#1%.png")),
            "file:///tmp/%C3%A9t%C3%A9%231%25.png"
        );
    }
}
