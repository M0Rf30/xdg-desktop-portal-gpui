//! `org.freedesktop.impl.portal.Wallpaper`: sets the desktop and lock screen picture.
//!
//! The picture is copied to `$XDG_DATA_HOME/backgrounds` first: the frontend hands over a
//! document-portal path that disappears with the request. It is applied through Mandara's
//! own CLI (`mandara msg wallpaper set`, and the live `/lock/*` settings), which talks to
//! the running shell; if Mandara cannot do it the request fails with response 2.

use std::{
    collections::HashMap,
    io::{Read, Seek, SeekFrom},
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
    process::Command,
};

use gpui::{
    Context, FocusHandle, InteractiveElement, IntoElement, ObjectFit, ParentElement, Render,
    StatefulInteractiveElement, Styled, StyledImage, Window, div, img, px,
};
use rust_i18n::t;
use zbus::{Connection, OwnedObjectPath, OwnedVariant};

use crate::{
    bridge::{Ui, unblock},
    dialog::{self, Cancel, Confirm, Reply},
    request,
    theme::Theme,
    widgets::{self, Kind},
};

/// Where the picture goes.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Target {
    Background,
    Lockscreen,
    Both,
}

impl Target {
    fn parse(value: &str) -> Option<Self> {
        match value {
            "background" => Some(Self::Background),
            "lockscreen" => Some(Self::Lockscreen),
            "both" => Some(Self::Both),
            _ => None,
        }
    }

    fn desktop(self) -> bool {
        self != Self::Lockscreen
    }

    fn lock(self) -> bool {
        self != Self::Background
    }
}

pub struct Portal {
    ui: Ui,
}

impl Portal {
    pub fn new(ui: Ui) -> Self {
        Self { ui }
    }
}

#[zbus::interface(name = "org.freedesktop.impl.portal.Wallpaper")]
impl Portal {
    #[zbus(name = "SetWallpaperURI")]
    async fn set_wallpaper_uri(
        &self,
        #[zbus(connection)] connection: &Connection,
        handle: OwnedObjectPath,
        _app_id: String,
        _parent_window: String,
        uri: String,
        options: HashMap<String, OwnedVariant>,
    ) -> u32 {
        let preview = options
            .get("show-preview")
            .and_then(|v| bool::try_from(v.try_clone().ok()?).ok())
            .unwrap_or(false);
        let target = options
            .get("set-on")
            .and_then(|v| String::try_from(v.try_clone().ok()?).ok())
            .and_then(|s| Target::parse(&s))
            .unwrap_or(Target::Background);

        let ui = self.ui.clone();
        let work = async move {
            let Some(source) = file_uri_path(&uri) else {
                log::warn!("not a local file URI: {uri}");
                return request::failed();
            };
            let target = if preview {
                let shown = source.clone();
                let picked = dialog::show(
                    &ui,
                    dialog::Options::new(t!("wallpaper.window_title").into_owned(), 520.0, 520.0),
                    move |reply, window, cx| Preview::new(shown, target, reply, window, cx),
                )
                .await;
                match picked {
                    Some(target) => target,
                    None => return request::cancelled(),
                }
            } else {
                target
            };
            match unblock(move || apply(&source, target)).await {
                Ok(()) => (request::SUCCESS, request::Results::new()),
                Err(e) => {
                    log::warn!("cannot set the wallpaper: {e}");
                    request::failed()
                }
            }
        };
        request::run(connection, handle, work).await.0
    }
}

/// The local path of a `file://` URI.
fn file_uri_path(uri: &str) -> Option<PathBuf> {
    let rest = uri.strip_prefix("file://")?;
    let path = rest.strip_prefix("localhost").unwrap_or(rest);
    if !path.starts_with('/') {
        return None;
    }
    let decoded = percent_encoding::percent_decode_str(path)
        .decode_utf8()
        .ok()?;
    Some(PathBuf::from(decoded.into_owned()))
}

fn backgrounds_dir() -> std::io::Result<PathBuf> {
    let data = std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/share")))
        .ok_or_else(|| std::io::Error::other("no data directory"))?;
    Ok(data.join("backgrounds"))
}

/// Largest picture accepted as a wallpaper.
const MAX_PICTURE_BYTES: u64 = 64 * 1024 * 1024;

/// Whether `head` (the first bytes of a file) carries a known image signature.
fn is_image(head: &[u8]) -> bool {
    if head.starts_with(b"\x89PNG\r\n\x1a\n")
        || head.starts_with(&[0xff, 0xd8, 0xff])
        || head.starts_with(b"GIF87a")
        || head.starts_with(b"GIF89a")
        || head.starts_with(&[0xff, 0x0a])
        || head.starts_with(&[
            0, 0, 0, 0x0c, b'J', b'X', b'L', b' ', 0x0d, 0x0a, 0x87, 0x0a,
        ])
    {
        return true;
    }
    if head.len() >= 12 && &head[..4] == b"RIFF" && &head[8..12] == b"WEBP" {
        return true;
    }
    if head.len() >= 12 && &head[4..8] == b"ftyp" && matches!(&head[8..12], b"avif" | b"avis") {
        return true;
    }
    let text = head.strip_prefix(b"\xef\xbb\xbf").unwrap_or(head);
    let text = text.trim_ascii_start();
    text.starts_with(b"<?xml") || text.starts_with(b"<svg") || text.starts_with(b"<!--")
}

/// Whether the two open files hold the same bytes; `len` is their shared length.
fn same_content(mut a: impl Read, mut b: impl Read) -> std::io::Result<bool> {
    let (mut buf_a, mut buf_b) = ([0u8; 64 * 1024], [0u8; 64 * 1024]);
    loop {
        let n = a.read(&mut buf_a)?;
        if n == 0 {
            return Ok(b.read(&mut buf_b)? == 0);
        }
        if b.read_exact(&mut buf_b[..n]).is_err() || buf_a[..n] != buf_b[..n] {
            return Ok(false);
        }
    }
}

/// Copies `source` into `dir` and returns the copy. `source` must be a regular image file
/// of at most [`MAX_PICTURE_BYTES`]. An existing file of the same name and content is
/// reused; one with different content gets a numeric suffix. New files are private (0600).
fn store(source: &Path, dir: &Path) -> std::io::Result<PathBuf> {
    let invalid = |msg: &str| std::io::Error::new(std::io::ErrorKind::InvalidInput, msg.to_owned());
    let mut input = std::fs::File::open(source)?;
    let meta = input.metadata()?;
    if !meta.is_file() {
        return Err(invalid("not a regular file"));
    }
    let len = meta.len();
    if len > MAX_PICTURE_BYTES {
        return Err(invalid("picture is too large"));
    }
    let mut head = [0u8; 512];
    let mut filled = 0;
    while filled < head.len() {
        let n = input.read(&mut head[filled..])?;
        if n == 0 {
            break;
        }
        filled += n;
    }
    if !is_image(&head[..filled]) {
        return Err(invalid("not a recognised image"));
    }
    std::fs::create_dir_all(dir)?;
    let stem = source
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("wallpaper");
    let ext = source.extension().and_then(|s| s.to_str());
    for n in 0.. {
        let name = match (n, ext) {
            (0, Some(ext)) => format!("{stem}.{ext}"),
            (0, None) => stem.to_owned(),
            (n, Some(ext)) => format!("{stem}-{n}.{ext}"),
            (n, None) => format!("{stem}-{n}"),
        };
        let candidate = dir.join(name);
        input.seek(SeekFrom::Start(0))?;
        let created = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&candidate);
        match created {
            Ok(mut out) => {
                let copied = std::io::copy(&mut (&mut input).take(MAX_PICTURE_BYTES + 1), &mut out);
                if !matches!(copied, Ok(c) if c <= MAX_PICTURE_BYTES) {
                    drop(out);
                    let _ = std::fs::remove_file(&candidate);
                    return Err(copied
                        .err()
                        .unwrap_or_else(|| invalid("picture is too large")));
                }
                return Ok(candidate);
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                let Ok(existing) = std::fs::File::open(&candidate) else {
                    continue;
                };
                if existing
                    .metadata()
                    .is_ok_and(|m| m.is_file() && m.len() == len)
                    && same_content(&input, &existing)?
                {
                    return Ok(candidate);
                }
            }
            Err(e) => return Err(e),
        }
    }
    unreachable!("the suffix search ends at the first free name")
}

/// Runs `mandara msg <args>`; the error carries what Mandara printed.
fn mandara(args: &[&str]) -> std::io::Result<()> {
    let output = Command::new("mandara").arg("msg").args(args).output()?;
    if output.status.success() {
        return Ok(());
    }
    Err(std::io::Error::other(format!(
        "mandara msg {} failed: {}",
        args.join(" "),
        String::from_utf8_lossy(&output.stderr).trim()
    )))
}

fn apply(source: &Path, target: Target) -> std::io::Result<()> {
    let stored = store(source, &backgrounds_dir()?)?;
    let path = stored
        .to_str()
        .ok_or_else(|| std::io::Error::other("the path is not UTF-8"))?;
    if target.desktop() {
        mandara(&["wallpaper", "set", path])?;
    }
    if target == Target::Both {
        mandara(&["config", "set", "/lock/background", "\"wallpaper\""])?;
    } else if target.lock() {
        let json = serde_json::to_string(path).map_err(std::io::Error::other)?;
        mandara(&["config", "set", "/lock/image", &json])?;
        mandara(&["config", "set", "/lock/background", "\"image\""])?;
    }
    Ok(())
}

// The preview

struct Preview {
    focus: FocusHandle,
    image: PathBuf,
    target: Target,
    reply: Reply<Target>,
}

impl Preview {
    fn new(
        image: PathBuf,
        target: Target,
        reply: Reply<Target>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let focus = cx.focus_handle();
        window.focus(&focus, cx);
        Self {
            focus,
            image,
            target,
            reply,
        }
    }
}

impl Render for Preview {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = Theme::get(cx);
        let preview = div()
            .flex_1()
            .min_h_0()
            .rounded_md()
            .overflow_hidden()
            .bg(t.surface)
            .border_1()
            .border_color(t.border)
            .child(
                img(self.image.clone())
                    .size_full()
                    .object_fit(ObjectFit::Cover),
            );
        let choices = div().flex().gap_2().children(
            [
                (
                    Target::Background,
                    "wallpaper-desktop",
                    t!("wallpaper.desktop").into_owned(),
                ),
                (
                    Target::Lockscreen,
                    "wallpaper-lock",
                    t!("wallpaper.lock_screen").into_owned(),
                ),
                (
                    Target::Both,
                    "wallpaper-both",
                    t!("wallpaper.both").into_owned(),
                ),
            ]
            .map(|(target, id, label)| {
                widgets::row(id, self.target == target, &t)
                    .flex_1()
                    .justify_center()
                    .child(div().text_sm().text_color(t.fg).child(label))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.target = target;
                        cx.notify();
                    }))
            }),
        );
        dialog::root(&self.focus, &t)
            .on_action(cx.listener(|this, _: &Cancel, window, _| this.reply.cancel(window)))
            .on_action(cx.listener(|this, _: &Confirm, window, _| {
                let target = this.target;
                this.reply.send(target, window)
            }))
            .child(dialog::header(
                None,
                t!("wallpaper.title").into_owned(),
                Some(t!("wallpaper.subtitle").into_owned().into()),
                &t,
            ))
            .child(
                dialog::body()
                    .child(div().h(px(0.0)))
                    .child(preview)
                    .child(choices),
            )
            .child(
                dialog::footer(&t)
                    .child(
                        widgets::button(
                            "cancel",
                            t!("common.cancel").into_owned(),
                            Kind::Secondary,
                            false,
                            &t,
                        )
                        .on_click(cx.listener(|this, _, window, _| this.reply.cancel(window))),
                    )
                    .child(
                        widgets::button(
                            "set",
                            t!("wallpaper.set").into_owned(),
                            Kind::Primary,
                            false,
                            &t,
                        )
                        .on_click(cx.listener(|this, _, window, _| {
                            let target = this.target;
                            this.reply.send(target, window)
                        })),
                    ),
            )
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use super::*;

    #[test]
    fn uris_become_paths() {
        assert_eq!(
            file_uri_path("file:///run/user/1/doc/a%20b.png"),
            Some(PathBuf::from("/run/user/1/doc/a b.png"))
        );
        assert_eq!(file_uri_path("https://example.org/a.png"), None);
        assert_eq!(file_uri_path("file://host/a.png"), None);
    }

    #[test]
    fn store_keeps_distinct_pictures_apart() {
        let dir = std::env::temp_dir().join(format!("xdpg-wall-{}", std::process::id()));
        let src = dir.join("src");
        std::fs::create_dir_all(&src).expect("dir");
        let (a, b) = (src.join("pic.png"), dir.join("pic.png"));
        std::fs::write(&a, b"\x89PNG\r\n\x1a\none").expect("write");
        std::fs::write(&b, b"\x89PNG\r\n\x1a\ntwo").expect("write");
        let out = dir.join("out");
        let first = store(&a, &out).expect("store");
        assert_eq!(store(&a, &out).expect("again"), first);
        let second = store(&b, &out).expect("store");
        assert_ne!(first, second);
        assert_eq!(
            std::fs::read(&second).expect("read"),
            b"\x89PNG\r\n\x1a\ntwo"
        );
        let mode = std::fs::metadata(&second)
            .expect("meta")
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn store_rejects_non_images_and_directories() {
        let dir = std::env::temp_dir().join(format!("xdpg-wall-bad-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("dir");
        let text = dir.join("notes.png");
        std::fs::write(&text, b"just text").expect("write");
        assert!(store(&text, &dir.join("out")).is_err());
        assert!(store(&dir, &dir.join("out")).is_err());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn image_signatures() {
        assert!(is_image(b"RIFF\0\0\0\0WEBPVP8 "));
        assert!(is_image(b"\0\0\0\x1cftypavif"));
        assert!(is_image(b"GIF89a"));
        assert!(is_image(b" <svg/>"));
        assert!(!is_image(b"#!/bin/sh\n"));
        assert!(!is_image(b""));
    }
}
