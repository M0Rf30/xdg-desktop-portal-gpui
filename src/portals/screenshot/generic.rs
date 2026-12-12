//! The screenshot portal on compositors that are not niri: pictures taken through the
//! Wayland capture protocols, see [`crate::capture`], and everything that niri's IPC does for
//! us there done here.
//!
//! * **Screen** is every output captured and laid out like the compositor does, written as one
//!   PNG ([`capture::compose`]).
//! * **Area** captures every output too and opens one overlay per output (see [`area`]): a
//!   surface without an output lands wherever the compositor likes, which cannot be told
//!   from here, while an overlay bound to an output shows exactly that output's picture. The
//!   selection stays within one output and the file is that output's picture cropped.
//! * **Window** lists the windows of `ext-foreign-toplevel-list-v1` in a dialog of our own
//!   ([`windows`]); **active window** asks the compositor which one has focus ([`active`]).
//!   Both capture the window's own contents, whatever lies over it.
//! * **PickColor** is the area overlays again, answering on a click with the pixel under it.
//!
//! A target is only offered when it works on the running compositor: [`targets`].

use std::{
    io,
    path::PathBuf,
    sync::Arc,
    time::{SystemTime, UNIX_EPOCH},
};

use super::{Capture, Target, active, area, pause, picture_dir, windows};
use crate::{
    APP_ID,
    bridge::{Ui, unblock},
    capture::{self, Image, OutputShot, Source, Support},
    compositor::{hyprland, sway},
};

/// What the compositor offers, from its globals.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Caps {
    pub support: Support,
    /// The overlays of an area or a colour need `zwlr_layer_shell_v1`.
    pub layer_shell: bool,
    /// How the focused window is found, if it can be.
    pub active: Option<active::Source>,
}

/// What the compositor with these `interfaces` offers; `sway` and `hyprland` tell whether
/// their IPC sockets exist.
fn caps_of(interfaces: &[String], sway: bool, hyprland: bool) -> Caps {
    Caps {
        support: capture::support_of(interfaces),
        layer_shell: interfaces.iter().any(|i| i == "zwlr_layer_shell_v1"),
        active: active::source_of(sway, hyprland, interfaces),
    }
}

/// What the running compositor offers; nothing when it cannot be asked. Blocking.
pub fn probe() -> Caps {
    capture::interfaces().map_or(
        Caps {
            support: Support::default(),
            layer_shell: false,
            active: None,
        },
        |interfaces| {
            caps_of(
                &interfaces,
                sway::socket().is_some(),
                hyprland::instance().is_some(),
            )
        },
    )
}

/// The `AvailableTargets` bits for `caps`.
pub fn targets(caps: Caps) -> u32 {
    targets_of(caps.support, caps.layer_shell, caps.active.is_some())
}

fn targets_of(support: Support, layer_shell: bool, active: bool) -> u32 {
    let mut targets = 0;
    if support.outputs {
        targets |= Target::Screen.bit();
        if layer_shell {
            targets |= Target::Area.bit();
        }
    }
    if support.toplevels {
        targets |= Target::Window.bit();
        if active {
            targets |= Target::ActiveWindow.bit();
        }
    }
    targets
}

/// Takes the picture `capture` describes; `None` when the user backed out. `settle` is the
/// time the closed dialog needs to leave the screen; the window picker is a child of
/// `parent_window`.
pub async fn take(
    ui: &Ui,
    parent_window: &str,
    capture: Capture,
    settle: std::time::Duration,
) -> io::Result<Option<PathBuf>> {
    let delay = std::time::Duration::from_secs(capture.delay.into());
    let cursor = capture.pointer;
    match capture.target {
        Target::Screen => {
            pause(settle + delay).await;
            unblock(move || {
                let shots = capture::shoot_outputs(cursor)?;
                let image = capture::compose(&shots)
                    .ok_or_else(|| io::Error::other("nothing to compose"))?;
                save(&image).map(Some)
            })
            .await
        }
        Target::Area => {
            pause(settle + delay).await;
            let (images, screens, _scratch) = unblock(move || overlays(cursor)).await?;
            let Some((index, region)) = area::select_on(ui, screens).await? else {
                return Ok(None);
            };
            let image = images
                .get(index)
                .cloned()
                .ok_or_else(|| io::Error::other("the answer is from an unknown output"))?;
            unblock(move || {
                let rect = area::pixel_rect(region, image.width, image.height);
                save(&image.crop(rect)).map(Some)
            })
            .await
        }
        Target::Window => {
            let windows = unblock(capture::toplevels).await?;
            let others = windows.into_iter().filter(|w| w.app_id != APP_ID).collect();
            let picked = windows::pick(ui, parent_window, others, capture.requester).await?;
            let Some(identifier) = picked else {
                return Ok(None);
            };
            pause(delay).await;
            unblock(move || grab_window(&identifier, cursor))
                .await
                .map(Some)
        }
        Target::ActiveWindow => {
            pause(settle + delay).await;
            unblock(move || {
                let toplevels = capture::toplevels()?;
                let source = active::source_of(
                    sway::socket().is_some(),
                    hyprland::instance().is_some(),
                    &capture::interfaces()?,
                )
                .ok_or_else(|| io::Error::other("the focused window cannot be told"))?;
                let window = active::focused(source, &toplevels)?
                    .ok_or_else(|| io::Error::other("no window has focus"))?;
                grab_window(&window.identifier, cursor)
            })
            .await
            .map(Some)
        }
    }
}

/// The colour the user clicks, as red, green and blue in 0 to 1; `None` when they backed out.
pub async fn pick_color(ui: &Ui) -> io::Result<Option<(f64, f64, f64)>> {
    let (images, screens, _scratch) = unblock(|| overlays(false)).await?;
    let Some((index, region)) = area::pick_on(ui, screens).await? else {
        return Ok(None);
    };
    let image = images
        .get(index)
        .ok_or_else(|| io::Error::other("the answer is from an unknown output"))?;
    let (x, y) = area::pixel_at(region, image.width, image.height);
    let [r, g, b, _] = image
        .pixel(x, y)
        .ok_or_else(|| io::Error::other("the click is outside the picture"))?;
    let channel = |v: u8| f64::from(v) / 255.0;
    Ok(Some((channel(r), channel(g), channel(b))))
}

fn grab_window(identifier: &str, cursor: bool) -> io::Result<PathBuf> {
    save(&capture::image::grab(
        &Source::Toplevel(identifier.to_string()),
        cursor,
    )?)
}

/// Writes `image` where the portal keeps its pictures.
fn save(image: &Image) -> io::Result<PathBuf> {
    let path = super::new_picture_path()?;
    image.write_png(&path, png::Compression::default())?;
    Ok(path)
}

/// Files that are removed when dropped: the pictures the overlays show.
struct Scratch(Vec<PathBuf>);

impl Drop for Scratch {
    fn drop(&mut self) {
        for path in &self.0 {
            let _ = std::fs::remove_file(path);
        }
    }
}

/// Captures every output and prepares an overlay for each: the pictures, the overlays'
/// descriptions and the files they show, which go when the last is dropped.
fn overlays(cursor: bool) -> io::Result<(Vec<Arc<Image>>, Vec<area::Screen>, Scratch)> {
    let shots = capture::shoot_outputs(cursor)?;
    let dir = picture_dir()?;
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let mut scratch = Scratch(Vec::new());
    let mut images = Vec::new();
    let mut screens = Vec::new();
    for (index, OutputShot { output, image }) in shots.into_iter().enumerate() {
        let file = dir.join(format!("overlay-{nanos}-{index}.png"));
        // Gone with the scratch even when writing fails half way.
        scratch.0.push(file.clone());
        image.write_png(&file, png::Compression::Fast)?;
        let image = Arc::new(image);
        screens.push(area::Screen {
            connector: output.name,
            file,
            image: image.clone(),
        });
        images.push(image);
    }
    Ok((images, screens, scratch))
}

#[cfg(test)]
mod tests {
    use super::*;

    const SCREEN: u32 = 1;
    const WINDOW: u32 = 2;
    const AREA: u32 = 4;
    const ACTIVE: u32 = 8;

    fn support(outputs: bool, toplevels: bool) -> Support {
        Support { outputs, toplevels }
    }

    #[test]
    fn nothing_is_offered_without_capture_protocols() {
        assert_eq!(targets_of(support(false, false), true, true), 0);
    }

    #[test]
    fn wlr_screencopy_only_offers_screens_and_areas() {
        assert_eq!(targets_of(support(true, false), false, true), SCREEN);
        assert_eq!(targets_of(support(true, false), true, true), SCREEN | AREA);
    }

    #[test]
    fn windows_need_the_ext_protocols_and_the_active_one_a_way_to_tell_focus() {
        assert_eq!(
            targets_of(support(true, true), true, false),
            SCREEN | WINDOW | AREA
        );
        assert_eq!(
            targets_of(support(true, true), true, true),
            SCREEN | WINDOW | AREA | ACTIVE
        );
        // Windows without monitors: still windows.
        assert_eq!(
            targets_of(support(false, true), false, true),
            WINDOW | ACTIVE
        );
    }

    #[test]
    fn caps_come_from_the_advertised_globals() {
        let globals: Vec<String> = [
            "wl_shm",
            "zwlr_screencopy_manager_v1",
            "zwlr_layer_shell_v1",
            "zwlr_foreign_toplevel_manager_v1",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        let caps = caps_of(&globals, false, false);
        assert!(caps.support.outputs && !caps.support.toplevels && caps.layer_shell);
        assert_eq!(caps.active, Some(active::Source::WlrForeignToplevel));
        // Only screencopy can serve a screen; the foreign-toplevel protocol cannot capture
        // a window, so the active window is not offered.
        assert_eq!(targets(caps), SCREEN | AREA);
        // A sway socket makes the focus known, but windows still need the ext protocols.
        assert_eq!(
            caps_of(&globals, true, false).active,
            Some(active::Source::Sway)
        );
    }
}
