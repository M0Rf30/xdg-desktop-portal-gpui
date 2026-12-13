//! `org.freedesktop.impl.portal.Screenshot`: screenshots and the colour picker.
//!
//! The targets (interface version 3) are served by one of two backends. With niri running
//! (or a GNOME-compatible screenshot service on the bus) by two niri facilities:
//!
//! * **Screen** goes through niri's GNOME-compatible `org.gnome.Shell.Screenshot`: `Screenshot`
//!   saves the picture in niri's own screenshot folder and says where, without touching the
//!   clipboard. It only handles a single output; with several, or without that service, the
//!   focused output is taken through niri's IPC instead.
//! * **Window** (the user clicks one) and **active window** use niri's IPC, see [`niri`]:
//!   its screenshot actions are the only way to get a window's picture, and they copy it to
//!   the clipboard and raise niri's own notification as well.
//! * **Area** takes the screen picture and lets the user drag a rectangle over it in an
//!   overlay of our own, see [`area`], then crops the file.
//!
//! `PickColor` runs niri's own on-screen picker through the GNOME service.
//!
//! Anywhere else (sway, Hyprland, river, labwc…) the pictures come from the Wayland capture
//! protocols and the rest is done by us, see [`generic`]: the screen is a composite of every
//! output, the area is picked on one overlay per output, the window from a dialog, the active
//! window by asking the compositor, and the colour with the same overlays.
//!
//! The interactive dialog (target, pointer, delay) sits in front of all of it, offering what
//! the backend can do right now. The frontend (impl version 3)
//! has already asked for the user's permission before a non-interactive request reaches us,
//! so those capture straight away.

mod active;
mod area;
mod generic;
mod niri;
mod windows;

use std::{
    collections::HashMap,
    io,
    os::unix::ffi::OsStrExt,
    path::{Path, PathBuf},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use gpui::{
    Context, FocusHandle, InteractiveElement, IntoElement, ParentElement, Render, SharedString,
    StatefulInteractiveElement, Styled, Window, div, prelude::FluentBuilder, px,
};
use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, percent_encode};
use zbus::{Connection, OwnedObjectPath, OwnedVariant, Variant, fdo, names::BusName, proxy};

use self::niri::{Niri, Shot};
use crate::{
    bridge::{Ui, unblock},
    desktop,
    dialog::{self, Cancel, Confirm, Reply},
    request::{self, Results},
    theme::Theme,
    widgets::{self, Kind, Mirrored},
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

/// Waits `duration` without blocking the bus executor or spending a thread on it.
pub(super) async fn sleep(duration: Duration) {
    async_io::Timer::after(duration).await;
}

/// Name of niri's GNOME-compatible screenshot service.
const SHELL_NAME: &str = "org.gnome.Shell.Screenshot";

// Targets

/// What a screenshot shows. The values are the bits of `AvailableTargets` and of the
/// request's `target` option.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Target {
    Screen = 1,
    Window = 2,
    Area = 4,
    ActiveWindow = 8,
}

impl Target {
    /// In the order the dialog lists them.
    const ALL: [Target; 4] = [
        Target::Screen,
        Target::Window,
        Target::Area,
        Target::ActiveWindow,
    ];

    fn bit(self) -> u32 {
        self as u32
    }

    /// The target a single bit stands for; `None` for zero, several bits or unknown ones.
    fn from_bit(bit: u32) -> Option<Self> {
        Self::ALL.into_iter().find(|t| t.bit() == bit)
    }
}

/// The `AvailableTargets` bitmask. Pictures of the screen need either niri's GNOME service
/// or its IPC; windows and areas need the IPC (window ids, window pictures).
fn available_targets(shell: bool, niri: bool) -> u32 {
    let mut targets = 0;
    if shell || niri {
        targets |= Target::Screen.bit();
    }
    if niri {
        targets |= Target::Window.bit() | Target::Area.bit() | Target::ActiveWindow.bit();
    }
    targets
}

/// The target of a request. Without a `target` option the previous behaviour is kept: the
/// screen. With one it must be a single advertised target; `Err` holds the rejected value.
fn negotiate(requested: Option<u32>, available: u32) -> Result<Target, u32> {
    let Some(bit) = requested else {
        return Ok(Target::Screen);
    };
    Target::from_bit(bit)
        .filter(|t| available & t.bit() != 0)
        .ok_or(bit)
}

/// The target the dialog starts on: the hint, else the first one on offer.
fn initial_target(hint: Option<Target>, available: u32) -> Target {
    hint.filter(|t| available & t.bit() != 0)
        .or_else(|| Target::ALL.into_iter().find(|t| available & t.bit() != 0))
        .unwrap_or(Target::Screen)
}

/// What takes the pictures.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Backend {
    /// niri's IPC and the GNOME-compatible service.
    Niri,
    /// The Wayland capture protocols, see [`generic`].
    Generic,
}

pub struct Portal {
    ui: Ui,
    niri: Option<Niri>,
}

impl Portal {
    pub fn new(ui: Ui) -> Self {
        Self {
            ui,
            niri: Niri::from_env(),
        }
    }

    /// The backend and the targets that work right now: probed on every call, since niri or
    /// its GNOME service may come and go. Either of them selects the niri backend; without
    /// both, the capture protocols are asked what they can do.
    async fn available(&self, connection: &Connection) -> (Backend, u32) {
        let shell = shell_present(connection).await;
        let niri = match self.niri.clone() {
            Some(niri) => unblock(move || niri.reachable()).await,
            None => false,
        };
        if shell || niri {
            (Backend::Niri, available_targets(shell, niri))
        } else {
            let caps = unblock(generic::probe).await;
            (Backend::Generic, generic::targets(caps))
        }
    }
}

/// Whether anything serves [`SHELL_NAME`].
async fn shell_present(connection: &Connection) -> bool {
    let Ok(name) = BusName::try_from(SHELL_NAME) else {
        return false;
    };
    match fdo::DBusProxy::new(connection).await {
        Ok(bus) => bus.name_has_owner(name).await.unwrap_or(false),
        Err(_) => false,
    }
}

fn flag(options: &HashMap<String, OwnedVariant>, key: &str) -> Option<bool> {
    options
        .get(key)
        .and_then(|v| bool::try_from(v.try_clone().ok()?).ok())
}

fn number(options: &HashMap<String, OwnedVariant>, key: &str) -> Option<u32> {
    options
        .get(key)
        .and_then(|v| u32::try_from(v.try_clone().ok()?).ok())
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

/// The directory the portal keeps its pictures in: the runtime directory's.
fn picture_dir() -> io::Result<PathBuf> {
    // No fallback to /tmp: another user could pre-create the path or read the pictures there.
    let runtime = std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .ok_or_else(|| io::Error::other("XDG_RUNTIME_DIR is not set"))?;
    let dir = runtime.join(crate::APP_ID);
    std::fs::create_dir_all(&dir)?;
    Ok(dir)
}

/// How long a saved picture stays before a later screenshot removes it.
const KEEP_PICTURES: std::time::Duration = std::time::Duration::from_secs(600);

/// Removes `screenshot-*.png` files in `dir` last modified more than `keep` ago.
fn prune_pictures(dir: &Path, keep: std::time::Duration) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if !(name.starts_with("screenshot-") && name.ends_with(".png")) {
            continue;
        }
        let old = entry
            .metadata()
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.elapsed().ok())
            .is_some_and(|age| age > keep);
        if old {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

/// A new file name for a picture, for when the compositor does not save it itself.
///
/// Older `screenshot-*.png` files in the directory (tmpfs) are removed first. Apps read the
/// URI right after the response, so files younger than [`KEEP_PICTURES`] stay.
fn new_picture_path() -> io::Result<PathBuf> {
    prune_pictures(&picture_dir()?, KEEP_PICTURES);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    Ok(picture_dir()?.join(format!("screenshot-{nanos}.png")))
}

/// The answer for a picture in `path`.
fn done(path: &Path) -> (u32, Results) {
    let mut results = Results::new();
    results.insert(
        "uri".into(),
        Variant::from(file_uri(path)).try_into().expect("a string"),
    );
    (request::SUCCESS, results)
}

// Taking the picture

/// What the user asked for.
struct Capture {
    target: Target,
    pointer: bool,
    /// Seconds to wait before the picture.
    delay: u32,
    /// The name of the app that asked, when known, for the dialogs that follow.
    requester: Option<String>,
}

/// What a request has to work with.
struct Env {
    connection: Connection,
    ui: Ui,
    niri: Option<Niri>,
    backend: Backend,
    /// The window the app asked from, which the dialogs are children of.
    parent_window: String,
}

impl Env {
    fn niri(&self) -> io::Result<Niri> {
        self.niri
            .clone()
            .ok_or_else(|| io::Error::other("niri's IPC is not available"))
    }
}

/// Removes a picture that did not become the answer: the user backed out, the request was
/// closed, or cropping failed.
struct Discard(Option<PathBuf>);

impl Discard {
    fn keep(mut self) -> PathBuf {
        self.0.take().expect("kept once")
    }
}

impl Drop for Discard {
    fn drop(&mut self) {
        if let Some(path) = self.0.take() {
            let _ = std::fs::remove_file(path);
        }
    }
}

/// Waits `duration`, if there is any.
async fn pause(duration: Duration) {
    if !duration.is_zero() {
        sleep(duration).await;
    }
}

/// Takes the picture `capture` describes; `None` when the user backed out of picking a window
/// or an area. `settle` is the time the closed dialog needs to leave the screen.
async fn take(env: &Env, capture: Capture, settle: Duration) -> io::Result<Option<PathBuf>> {
    if env.backend == Backend::Generic {
        return generic::take(&env.ui, &env.parent_window, capture, settle).await;
    }
    let delay = Duration::from_secs(capture.delay.into());
    let pointer = capture.pointer;
    match capture.target {
        Target::Screen => {
            pause(settle + delay).await;
            screen(env, pointer).await.map(Some)
        }
        Target::ActiveWindow => {
            pause(settle + delay).await;
            let niri = env.niri()?;
            let focused = {
                let niri = niri.clone();
                unblock(move || niri.focused_window()).await?
            };
            let id = focused.ok_or_else(|| io::Error::other("no window has focus"))?;
            window(niri, id, pointer).await.map(Some)
        }
        Target::Window => {
            let niri = env.niri()?;
            let picked = {
                let niri = niri.clone();
                unblock(move || niri.pick_window()).await?
            };
            let Some(id) = picked else {
                return Ok(None);
            };
            pause(delay).await;
            window(niri, id, pointer).await.map(Some)
        }
        Target::Area => {
            pause(settle + delay).await;
            let picture = Discard(Some(screen(env, pointer).await?));
            let path = picture.0.clone().expect("just set");
            let Some(region) = area::select(&env.ui, path.clone()).await? else {
                return Ok(None);
            };
            unblock(move || area::crop(&path, region)).await?;
            Ok(Some(picture.keep()))
        }
    }
}

async fn window(niri: Niri, id: u64, pointer: bool) -> io::Result<PathBuf> {
    unblock(move || niri.screenshot(Shot::Window { id, pointer })).await
}

/// A picture of the screen: through niri's GNOME service, which leaves the clipboard alone,
/// or, where that fails (it handles one output only), of the focused output through niri's
/// IPC.
async fn screen(env: &Env, pointer: bool) -> io::Result<PathBuf> {
    let error = match shell_screenshot(&env.connection, pointer).await {
        Ok(path) => return Ok(path),
        Err(e) => e,
    };
    let Some(niri) = env.niri.clone() else {
        return Err(error);
    };
    log::info!("the GNOME screenshot call failed ({error}); taking the focused output via niri");
    unblock(move || niri.screenshot(Shot::Screen { pointer })).await
}

async fn shell_screenshot(connection: &Connection, pointer: bool) -> io::Result<PathBuf> {
    let shell = ShellProxy::new(connection)
        .await
        .map_err(io::Error::other)?;
    match shell
        .screenshot(pointer, false, "")
        .await
        .map_err(io::Error::other)?
    {
        (true, path) if !path.is_empty() => Ok(PathBuf::from(path)),
        _ => Err(io::Error::other("the compositor took no screenshot")),
    }
}

#[zbus::interface(name = "org.freedesktop.impl.portal.Screenshot")]
impl Portal {
    #[zbus(property, name = "version")]
    fn version(&self) -> u32 {
        3
    }

    #[zbus(property, name = "AvailableTargets")]
    async fn available_targets(&self, #[zbus(connection)] connection: &Connection) -> u32 {
        self.available(connection).await.1
    }

    #[zbus(out_args("response", "results"))]
    async fn screenshot(
        &self,
        #[zbus(connection)] connection: &Connection,
        handle: OwnedObjectPath,
        app_id: String,
        parent_window: String,
        options: HashMap<String, OwnedVariant>,
    ) -> (u32, Results) {
        let interactive = flag(&options, "interactive").unwrap_or(false);
        let requested = number(&options, "target");
        let (backend, available) = self.available(connection).await;
        let env = Env {
            connection: connection.clone(),
            ui: self.ui.clone(),
            niri: self.niri.clone(),
            backend,
            parent_window,
        };
        let work = async move {
            let target = match negotiate(requested, available) {
                Ok(target) => target,
                Err(bit) => {
                    log::warn!("screenshot target {bit:#x} is not available ({available:#x})");
                    return request::failed();
                }
            };
            let mut capture = Capture {
                target,
                pointer: false,
                delay: 0,
                requester: None,
            };
            let mut settle = Duration::ZERO;
            if interactive {
                let requester = if app_id.is_empty() {
                    None
                } else {
                    let id = app_id.clone();
                    Some(unblock(move || desktop::app_info(&id).name).await)
                };
                let initial = initial_target(requested.and_then(Target::from_bit), available);
                let choice = dialog::show(
                    &env.ui,
                    dialog::Options::new(
                        rust_i18n::t!("screenshot.title").into_owned(),
                        420.0,
                        460.0,
                    )
                    .parent(&env.parent_window),
                    move |reply, window, cx| {
                        Dialog::new(requester, available, initial, reply, window, cx)
                    },
                )
                .await;
                capture = match dialog::answered(choice) {
                    Ok(choice) => choice,
                    Err(response) => return response,
                };
                settle = DIALOG_GONE;
            }
            match take(&env, capture, settle).await {
                Ok(Some(path)) => done(&path),
                Ok(None) => request::cancelled(),
                Err(e) => {
                    log::warn!("screenshot failed: {e}");
                    request::failed()
                }
            }
        };
        request::run(connection, handle, work).await
    }

    #[zbus(out_args("response", "results"))]
    async fn pick_color(
        &self,
        #[zbus(connection)] connection: &Connection,
        handle: OwnedObjectPath,
        _app_id: String,
        _parent_window: String,
        _options: HashMap<String, OwnedVariant>,
    ) -> (u32, Results) {
        let shell_connection = connection.clone();
        let ui = self.ui.clone();
        let work = async move {
            if !shell_present(&shell_connection).await {
                return match generic::pick_color(&ui).await {
                    Ok(Some(color)) => {
                        let mut results = Results::new();
                        results.insert(
                            "color".into(),
                            Variant::from(color).try_into().expect("a colour"),
                        );
                        (request::SUCCESS, results)
                    }
                    Ok(None) => request::cancelled(),
                    Err(e) => {
                        log::warn!("cannot pick a colour: {e}");
                        request::failed()
                    }
                };
            }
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

struct Dialog {
    focus: FocusHandle,
    requester: Option<String>,
    /// The targets on offer.
    available: u32,
    target: Target,
    pointer: bool,
    delay: u32,
    reply: Reply<Capture>,
}

impl Dialog {
    fn new(
        requester: Option<String>,
        available: u32,
        target: Target,
        reply: Reply<Capture>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let focus = cx.focus_handle();
        window.focus(&focus, cx);
        Self {
            focus,
            requester,
            available,
            target,
            pointer: false,
            delay: 0,
            reply,
        }
    }

    fn confirm(&mut self, window: &mut Window) {
        let capture = Capture {
            target: self.target,
            pointer: self.pointer,
            delay: self.delay,
            requester: self.requester.clone(),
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

impl Target {
    /// Title and explanation in the dialog.
    fn describe(self) -> (String, String) {
        let (title, detail) = match self {
            Target::Screen => ("screenshot.screen", "screenshot.screen_detail"),
            Target::Window => ("screenshot.window", "screenshot.window_detail"),
            Target::Area => ("screenshot.area", "screenshot.area_detail"),
            Target::ActiveWindow => (
                "screenshot.active_window",
                "screenshot.active_window_detail",
            ),
        };
        (
            rust_i18n::t!(title).into_owned(),
            rust_i18n::t!(detail).into_owned(),
        )
    }
}

/// One line of the dialog: a title and an explanation on the left, a control on the right.
fn setting(title: &str, detail: &str, control: impl IntoElement, t: &Theme) -> impl IntoElement {
    widgets::card(t)
        .flex()
        .mirrored()
        .items_center()
        .justify_between()
        .gap_3()
        .px_3()
        .py_3()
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

        let targets = Target::ALL
            .into_iter()
            .filter(|target| self.available & target.bit() != 0)
            .enumerate()
            .map(|(i, target)| {
                let selected = self.target == target;
                let (title, detail) = target.describe();
                widgets::row(("target", i), selected, &t)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.target = target;
                        cx.notify();
                    }))
                    .child(
                        div()
                            .flex()
                            .mirrored()
                            .items_baseline()
                            .gap_3()
                            .min_w_0()
                            .child(div().text_sm().text_color(t.fg).child(title))
                            .child(div().map(widgets::small).text_color(t.muted).child(detail)),
                    )
            })
            .collect::<Vec<_>>();

        let pointer =
            widgets::switch("pointer", self.pointer, &t).on_click(cx.listener(|this, _, _, cx| {
                this.pointer = !this.pointer;
                cx.notify();
            }));

        let step = |id: &'static str, icon: &'static str, enabled: bool, t: &Theme| {
            widgets::icon_button(id, icon, enabled, t)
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
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap_1()
                            .child(widgets::label(
                                rust_i18n::t!("screenshot.target").into_owned(),
                                &t,
                            ))
                            .child(widgets::list_box(&t).children(targets)),
                    )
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
    fn pruning_keeps_fresh_and_foreign_files() {
        let dir = std::env::temp_dir().join(format!("xdpg-prune-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let shot = dir.join("screenshot-1.png");
        let other = dir.join("notes.txt");
        std::fs::write(&shot, b"x").unwrap();
        std::fs::write(&other, b"x").unwrap();
        prune_pictures(&dir, std::time::Duration::from_secs(600));
        assert!(shot.exists(), "a fresh picture stays");
        std::thread::sleep(std::time::Duration::from_millis(5));
        prune_pictures(&dir, std::time::Duration::ZERO);
        assert!(!shot.exists(), "an old picture goes");
        assert!(other.exists(), "other files stay");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn targets_follow_what_niri_offers() {
        assert_eq!(available_targets(false, false), 0);
        assert_eq!(available_targets(true, false), 1);
        assert_eq!(available_targets(false, true), 15);
        assert_eq!(available_targets(true, true), 15);
    }

    #[test]
    fn missing_target_keeps_the_old_behaviour() {
        assert_eq!(negotiate(None, 1), Ok(Target::Screen));
        assert_eq!(negotiate(None, 15), Ok(Target::Screen));
    }

    #[test]
    fn target_must_be_one_advertised_bit() {
        assert_eq!(negotiate(Some(8), 15), Ok(Target::ActiveWindow));
        assert_eq!(negotiate(Some(4), 15), Ok(Target::Area));
        // Not advertised.
        assert_eq!(negotiate(Some(2), 1), Err(2));
        // A bitmask, zero and unknown bits are not targets.
        assert_eq!(negotiate(Some(3), 15), Err(3));
        assert_eq!(negotiate(Some(0), 15), Err(0));
        assert_eq!(negotiate(Some(16), 31), Err(16));
    }

    #[test]
    fn dialog_starts_on_the_hint_when_it_is_offered() {
        assert_eq!(initial_target(Some(Target::Area), 15), Target::Area);
        assert_eq!(initial_target(Some(Target::Area), 1), Target::Screen);
        assert_eq!(initial_target(None, 15), Target::Screen);
        assert_eq!(initial_target(None, 14), Target::Window);
    }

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
