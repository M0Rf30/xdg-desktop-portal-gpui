//! `org.freedesktop.impl.portal.Wallpaper`: sets the desktop and lock screen picture.
//!
//! The picture is copied to `$XDG_DATA_HOME/backgrounds` first: the frontend hands over a
//! document-portal path that disappears with the request, and the copy's name is reduced to
//! characters that every backend below can carry.
//!
//! The desktop picture goes through the first backend that works, in this order: the user's
//! `[wallpaper] command`; Mandara (`mandara msg wallpaper set`) when its CLI exists and the
//! shell answers; then what the session offers: `awww`/`swww` with their daemon running,
//! sway's `output * bg`, hyprpaper under Hyprland, `plasma-apply-wallpaperimage` on KDE,
//! `gsettings` on GNOME and Cinnamon. sway forgets its `bg` on a config reload.
//!
//! Only `[wallpaper] lock-command` and Mandara (its live `/lock/*` settings) can set a lock
//! screen picture. Without either, asking for the lock screen alone fails with response 2, and
//! asking for both sets the desktop and logs that the lock screen was skipped.
//! If no backend works the request fails with response 2.

use std::{
    collections::HashMap,
    io::{Read, Seek, SeekFrom},
    os::unix::{fs::OpenOptionsExt, net::UnixStream},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::mpsc,
    time::{Duration, Instant},
};

use gpui::{
    Context, FocusHandle, ImageSource, InteractiveElement, IntoElement, ObjectFit, ParentElement,
    Render, StatefulInteractiveElement, Styled, StyledImage, Window, div, img, px,
};
use rust_i18n::t;
use zbus::{Connection, OwnedObjectPath, OwnedVariant};

use crate::{
    bridge::{Ui, unblock},
    compositor::{self, Compositor, hyprland, sway},
    config::{self, WallpaperConfig},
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
        parent_window: String,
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
                // Refuse before the preview decodes something that is no picture.
                let checked = source.clone();
                if let Err(e) = unblock(move || open_picture(&checked).map(drop)).await {
                    log::warn!("not a usable picture: {e}");
                    return request::failed();
                }
                let shown = source.clone();
                let picked = dialog::show(
                    &ui,
                    dialog::Options::new(t!("wallpaper.window_title").into_owned(), 520.0, 520.0)
                        .parent(&parent_window),
                    move |reply, window, cx| Preview::new(shown, target, reply, window, cx),
                )
                .await;
                match dialog::answered(picked) {
                    Ok(target) => target,
                    Err(response) => return response,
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

/// `name` with every character the backends cannot carry through their own syntax (quotes,
/// commas, `$`, backslashes, control characters, ...) replaced by `_`. Letters, digits (of any
/// script), spaces and ``._-+@()`` stay.
fn portable(name: &str) -> String {
    name.chars()
        .map(|c| {
            if c.is_alphanumeric() || " ._-+@()".contains(c) {
                c
            } else {
                '_'
            }
        })
        .collect()
}

/// Opens `source` if it is a regular, not oversized file with an image signature. Opened
/// without blocking so that a FIFO cannot hang the caller.
fn open_picture(source: &Path) -> std::io::Result<(std::fs::File, u64)> {
    let invalid = |msg: &str| std::io::Error::new(std::io::ErrorKind::InvalidInput, msg.to_owned());
    let mut input = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(nix::libc::O_NONBLOCK)
        .open(source)?;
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
    Ok((input, len))
}

/// Copies `source` into `dir` and returns the copy. `source` must be a regular image file
/// of at most [`MAX_PICTURE_BYTES`]. An existing file of the same name and content is
/// reused; one with different content gets a numeric suffix. New files are private (0600).
fn store(source: &Path, dir: &Path) -> std::io::Result<PathBuf> {
    let invalid = |msg: &str| std::io::Error::new(std::io::ErrorKind::InvalidInput, msg.to_owned());
    let (mut input, len) = open_picture(source)?;
    std::fs::create_dir_all(dir)?;
    let stem = source
        .file_stem()
        .and_then(|s| s.to_str())
        .map_or_else(|| "wallpaper".to_owned(), portable);
    let ext = source.extension().and_then(|s| s.to_str()).map(portable);
    let (stem, ext) = (stem.as_str(), ext.as_deref());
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

/// How long a wallpaper command may run before it is killed.
const COMMAND_TIMEOUT: Duration = Duration::from_secs(30);

/// Runs `argv` (no shell) with `env` added, to completion. The error carries what the program
/// printed on its standard error.
fn run(argv: &[String], env: &[(&str, &str)]) -> std::io::Result<()> {
    let (program, args) = argv
        .split_first()
        .ok_or_else(|| std::io::Error::other("empty command"))?;
    let mut child = Command::new(program)
        .args(args)
        .envs(env.iter().copied())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| std::io::Error::new(e.kind(), format!("{program}: {e}")))?;
    let (send, errors) = mpsc::channel();
    if let Some(mut stderr) = child.stderr.take() {
        std::thread::spawn(move || {
            let mut text = String::new();
            let _ = (&mut stderr).take(4096).read_to_string(&mut text);
            let _ = send.send(text);
            let _ = std::io::copy(&mut stderr, &mut std::io::sink());
        });
    }
    let deadline = Instant::now() + COMMAND_TIMEOUT;
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                format!("{program} did not finish in {COMMAND_TIMEOUT:?}"),
            ));
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    if status.success() {
        return Ok(());
    }
    let printed = errors
        .recv_timeout(Duration::from_millis(500))
        .unwrap_or_default();
    Err(std::io::Error::other(format!(
        "{} failed ({status}): {}",
        argv.join(" "),
        printed.trim()
    )))
}

fn words(argv: &[&str]) -> Vec<String> {
    argv.iter().map(|a| (*a).to_owned()).collect()
}

/// A user command with `{path}` replaced by the picture's path in every argument.
fn expand(argv: &[String], path: &str) -> Vec<String> {
    argv.iter().map(|a| a.replace("{path}", path)).collect()
}

/// What decides which backends apply, so that tests can stand in for the session.
trait Session {
    /// Whether `program` is in `PATH`.
    fn has(&self, program: &str) -> bool;
    /// Whether running `argv` exits successfully.
    fn succeeds(&self, argv: &[&str]) -> bool;
    /// Whether Mandara's shell answers on its socket.
    fn mandara_running(&self) -> bool;
    fn compositor(&self) -> Compositor;
    /// `XDG_CURRENT_DESKTOP`, split and lower-cased.
    fn desktops(&self) -> Vec<String>;
    /// Whether hyprpaper listens in the running Hyprland instance.
    fn hyprpaper_running(&self) -> bool;
}

/// The session this process runs in.
struct System;

impl Session for System {
    fn has(&self, program: &str) -> bool {
        std::env::var_os("PATH")
            .is_some_and(|path| std::env::split_paths(&path).any(|dir| dir.join(program).is_file()))
    }

    fn succeeds(&self, argv: &[&str]) -> bool {
        run(&words(argv), &[]).is_ok()
    }

    fn mandara_running(&self) -> bool {
        let runtime = std::env::var_os("XDG_RUNTIME_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(format!("/run/user/{}", nix::unistd::getuid())));
        UnixStream::connect(runtime.join("mandara.sock")).is_ok()
    }

    fn compositor(&self) -> Compositor {
        compositor::current()
    }

    fn desktops(&self) -> Vec<String> {
        std::env::var("XDG_CURRENT_DESKTOP")
            .unwrap_or_default()
            .split(':')
            .filter(|d| !d.is_empty())
            .map(str::to_ascii_lowercase)
            .collect()
    }

    fn hyprpaper_running(&self) -> bool {
        hyprland::instance().is_some_and(|dir| dir.join(".hyprpaper.sock").exists())
    }
}

/// One way of putting the picture on the desktop.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Backend {
    /// The user's `[wallpaper] command`.
    Command(Vec<String>),
    Mandara,
    /// `awww img` or `swww img`, whichever name the installed tool has.
    Swww(&'static str),
    /// `output * bg` through sway's IPC.
    Sway,
    /// `hyprctl hyprpaper`.
    Hyprpaper,
    /// `plasma-apply-wallpaperimage`.
    Plasma,
    /// `gsettings set <schema> picture-uri`, plus the dark variant where the schema has one.
    Gsettings {
        schema: &'static str,
        dark: bool,
    },
}

impl Backend {
    fn name(&self) -> &'static str {
        match self {
            Backend::Command(_) => "the configured command",
            Backend::Mandara => "Mandara",
            Backend::Swww(tool) => tool,
            Backend::Sway => "sway",
            Backend::Hyprpaper => "hyprpaper",
            Backend::Plasma => "Plasma",
            Backend::Gsettings { .. } => "gsettings",
        }
    }
}

/// The ways to put the picture on the lock screen.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Lock {
    /// The user's `[wallpaper] lock-command`.
    Command(Vec<String>),
    Mandara,
}

/// The backends to try for the desktop picture, best first: the user's command, Mandara, then
/// what the session offers.
fn desktop_backends(config: &WallpaperConfig, session: &dyn Session) -> Vec<Backend> {
    let mut chain = Vec::new();
    if let Some(argv) = &config.command {
        chain.push(Backend::Command(argv.clone()));
    }
    if session.has("mandara") && session.mandara_running() {
        chain.push(Backend::Mandara);
    }
    for tool in ["awww", "swww"] {
        if session.has(tool) && session.succeeds(&[tool, "query"]) {
            chain.push(Backend::Swww(tool));
        }
    }
    match session.compositor() {
        Compositor::Sway => chain.push(Backend::Sway),
        Compositor::Hyprland if session.has("hyprctl") && session.hyprpaper_running() => {
            chain.push(Backend::Hyprpaper);
        }
        _ => {}
    }
    let desktops = session.desktops();
    let desktop = |name: &str| desktops.iter().any(|d| d == name);
    if desktop("kde") && session.has("plasma-apply-wallpaperimage") {
        chain.push(Backend::Plasma);
    }
    if session.has("gsettings") {
        if desktop("gnome") || desktop("budgie") {
            chain.push(Backend::Gsettings {
                schema: "org.gnome.desktop.background",
                dark: true,
            });
        } else if desktop("x-cinnamon") || desktop("cinnamon") {
            chain.push(Backend::Gsettings {
                schema: "org.cinnamon.desktop.background",
                dark: false,
            });
        }
    }
    chain
}

/// The way to set the lock screen picture: the user's command, else Mandara, else none.
fn lock_backend(config: &WallpaperConfig, session: &dyn Session) -> Option<Lock> {
    if let Some(argv) = &config.lock_command {
        return Some(Lock::Command(argv.clone()));
    }
    (session.has("mandara") && session.mandara_running()).then_some(Lock::Mandara)
}

/// What a request will do.
#[derive(Debug, PartialEq, Eq)]
struct Plan {
    /// Empty when the request does not touch the desktop.
    desktop: Vec<Backend>,
    /// `None` when the lock screen is not asked for or cannot be set.
    lock: Option<Lock>,
}

/// Chooses the backends for `target`. Fails when nothing can do a part the request needs
/// alone: the desktop picture, or the lock screen when that is all it asks for. A request for
/// both still goes ahead for the desktop when only the lock screen has no way.
fn plan(config: &WallpaperConfig, session: &dyn Session, target: Target) -> std::io::Result<Plan> {
    let desktop = if target.desktop() {
        let chain = desktop_backends(config, session);
        if chain.is_empty() {
            return Err(std::io::Error::other(
                "no way to set the wallpaper: configure `[wallpaper] command`, run Mandara, \
                 awww/swww, sway, Hyprland with hyprpaper, KDE Plasma, GNOME or Cinnamon",
            ));
        }
        chain
    } else {
        Vec::new()
    };
    let lock = if target.lock() {
        lock_backend(config, session)
    } else {
        None
    };
    if target == Target::Lockscreen && lock.is_none() {
        return Err(std::io::Error::other(
            "no way to set the lock screen picture: configure `[wallpaper] lock-command` or run Mandara",
        ));
    }
    Ok(Plan { desktop, lock })
}

/// The sway command that sets `path` on every output.
///
/// sway parses the text several times: the command splitter, `$variable` replacement, quote
/// stripping and unescaping, and finally `wordexp(3)` on the file name, which would run
/// `$(...)` and expand globs. The name is therefore wrapped twice: single quotes for `wordexp`
/// inside double quotes for the command parser, with backslashes doubled so the unescaping
/// gives them back. A name that cannot be carried through that (quotes, `$`, control
/// characters) is refused; [`store`] never produces one in the file name.
fn sway_command(path: &str) -> std::io::Result<String> {
    if let Some(c) = path
        .chars()
        .find(|c| c.is_control() || matches!(c, '"' | '\'' | '$'))
    {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("sway cannot be given a path containing {c:?}"),
        ));
    }
    Ok(format!(
        "output * bg \"'{}'\" fill",
        path.replace('\\', "\\\\")
    ))
}

/// The `hyprctl` invocations that set `path` through hyprpaper, each with whether a failure
/// is fatal. Hyprpaper before 0.8 needs the picture preloaded and takes `unload` to free the
/// old ones; the current one rejects both, which is harmless. The request is `<monitor>,<path>`
/// and an empty monitor means all of them, so a comma in the path would be misread.
fn hyprpaper_commands(path: &str) -> std::io::Result<Vec<(Vec<String>, bool)>> {
    if path.chars().any(|c| c == ',' || c.is_control()) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "hyprpaper cannot be given a path containing a comma or control character",
        ));
    }
    Ok(vec![
        (words(&["hyprctl", "hyprpaper", "preload", path]), false),
        (
            words(&["hyprctl", "hyprpaper", "wallpaper", &format!(",{path}")]),
            true,
        ),
        (words(&["hyprctl", "hyprpaper", "unload", "unused"]), false),
    ])
}

/// Characters a `file://` URI path keeps as they are.
const URI_PATH: &percent_encoding::AsciiSet = &percent_encoding::NON_ALPHANUMERIC
    .remove(b'/')
    .remove(b'-')
    .remove(b'_')
    .remove(b'.')
    .remove(b'~');

/// The `gsettings` invocations that set `path` as the background in `schema`. The URI is
/// percent-encoded, so it needs no quoting beyond the GVariant string quotes.
fn gsettings_commands(schema: &str, dark: bool, path: &str) -> Vec<Vec<String>> {
    let uri = format!(
        "'file://{}'",
        percent_encoding::utf8_percent_encode(path, URI_PATH)
    );
    let set = |key: &str, value: &str| words(&["gsettings", "set", schema, key, value]);
    let mut commands = vec![set("picture-uri", &uri)];
    if dark {
        commands.push(set("picture-uri-dark", &uri));
    }
    commands.push(set("picture-options", "'zoom'"));
    commands
}

/// Runs `mandara msg <args>`; the error carries what Mandara printed.
fn mandara(args: &[&str]) -> std::io::Result<()> {
    let mut argv = words(&["mandara", "msg"]);
    argv.extend(words(args));
    run(&argv, &[])
}

impl Backend {
    fn set(&self, path: &str) -> std::io::Result<()> {
        match self {
            Backend::Command(argv) => run(&expand(argv, path), &[]),
            Backend::Mandara => mandara(&["wallpaper", "set", path]),
            Backend::Swww(tool) => run(&words(&[*tool, "img", path]), &[]),
            Backend::Sway => sway::Ipc::connect()?.run(&sway_command(path)?),
            Backend::Hyprpaper => {
                let signature = hyprland::instance()
                    .and_then(|dir| dir.file_name()?.to_str().map(str::to_owned))
                    .ok_or_else(|| std::io::Error::other("Hyprland's instance is not found"))?;
                let env = [("HYPRLAND_INSTANCE_SIGNATURE", signature.as_str())];
                for (argv, required) in hyprpaper_commands(path)? {
                    match run(&argv, &env) {
                        Err(e) if required => return Err(e),
                        Err(e) => log::debug!("hyprpaper: {e}"),
                        Ok(()) => {}
                    }
                }
                Ok(())
            }
            Backend::Plasma => run(&words(&["plasma-apply-wallpaperimage", path]), &[]),
            Backend::Gsettings { schema, dark } => gsettings_commands(schema, *dark, path)
                .iter()
                .try_for_each(|argv| run(argv, &[])),
        }
    }
}

impl Lock {
    /// Sets the lock screen picture. `follow_desktop` says Mandara just set the desktop
    /// picture, which its lock screen can then follow instead of showing a picture of its own.
    fn set(&self, path: &str, follow_desktop: bool) -> std::io::Result<()> {
        match self {
            Lock::Command(argv) => run(&expand(argv, path), &[]),
            Lock::Mandara if follow_desktop => {
                mandara(&["config", "set", "/lock/background", "\"wallpaper\""])
            }
            Lock::Mandara => {
                let json = serde_json::to_string(path).map_err(std::io::Error::other)?;
                mandara(&["config", "set", "/lock/image", &json])?;
                mandara(&["config", "set", "/lock/background", "\"image\""])
            }
        }
    }
}

/// Tries the backends in order and returns the first that worked; otherwise every failure.
fn set_desktop(chain: &[Backend], path: &str) -> std::io::Result<Backend> {
    let mut failures = Vec::new();
    for backend in chain {
        match backend.set(path) {
            Ok(()) => {
                log::info!("wallpaper set through {}", backend.name());
                return Ok(backend.clone());
            }
            Err(e) => {
                log::warn!("cannot set the wallpaper through {}: {e}", backend.name());
                failures.push(format!("{}: {e}", backend.name()));
            }
        }
    }
    Err(std::io::Error::other(failures.join("; ")))
}

fn apply(source: &Path, target: Target) -> std::io::Result<()> {
    let config = config::snapshot().wallpaper.clone();
    let plan = plan(&config, &System, target)?;
    let stored = store(source, &backgrounds_dir()?)?;
    let path = stored
        .to_str()
        .ok_or_else(|| std::io::Error::other("the path is not UTF-8"))?;
    let by = if plan.desktop.is_empty() {
        None
    } else {
        Some(set_desktop(&plan.desktop, path)?)
    };
    match plan.lock {
        Some(lock) => lock.set(path, by == Some(Backend::Mandara))?,
        None if target.lock() => log::info!(
            "the lock screen was left alone: set `[wallpaper] lock-command` or run Mandara to \
             change its picture"
        ),
        None => {}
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
        // gpui keeps decoded pictures by path for good, and the app may overwrite the file
        // and ask again.
        cx.on_release(|this: &mut Self, cx| {
            ImageSource::from(this.image.clone()).remove_asset(cx);
        })
        .detach();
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
        let preview = widgets::card(&t)
            .flex_1()
            .min_h(px(120.0))
            .overflow_hidden()
            .child(
                img(self.image.clone())
                    .size_full()
                    .object_fit(ObjectFit::Cover),
            );
        let choices = widgets::segmented(&t).children(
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
                widgets::segment(id, label, self.target == target, &t)
                    .flex_1()
                    .justify_center()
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

    #[derive(Default)]
    struct Fake {
        programs: Vec<&'static str>,
        /// Commands that succeed, as `program arg ...`.
        working: Vec<&'static str>,
        mandara: bool,
        compositor: Option<Compositor>,
        desktops: &'static str,
        hyprpaper: bool,
    }

    impl Session for Fake {
        fn has(&self, program: &str) -> bool {
            self.programs.contains(&program)
        }
        fn succeeds(&self, argv: &[&str]) -> bool {
            self.working.contains(&argv.join(" ").as_str())
        }
        fn mandara_running(&self) -> bool {
            self.mandara
        }
        fn compositor(&self) -> Compositor {
            self.compositor.unwrap_or(Compositor::Other)
        }
        fn desktops(&self) -> Vec<String> {
            self.desktops
                .split(':')
                .filter(|d| !d.is_empty())
                .map(str::to_ascii_lowercase)
                .collect()
        }
        fn hyprpaper_running(&self) -> bool {
            self.hyprpaper
        }
    }

    fn argv(words: &[&str]) -> Vec<String> {
        words.iter().map(|w| (*w).to_owned()).collect()
    }

    #[test]
    fn placeholders_expand_in_every_argument_without_a_shell() {
        let command = argv(&["set-bg", "--image={path}", "-o", "{path}"]);
        assert_eq!(
            expand(&command, "/home/a b/it's; rm -rf ~.png"),
            argv(&[
                "set-bg",
                "--image=/home/a b/it's; rm -rf ~.png",
                "-o",
                "/home/a b/it's; rm -rf ~.png"
            ])
        );
        assert_eq!(expand(&argv(&["x", "{pat}"]), "/p"), argv(&["x", "{pat}"]));
    }

    #[test]
    fn sway_gets_the_path_through_both_of_its_parsers() {
        assert_eq!(
            sway_command("/home/me/Pictures/a b.png").unwrap(),
            "output * bg \"'/home/me/Pictures/a b.png'\" fill"
        );
        // Separators and expansions stay inside the quotes.
        assert_eq!(
            sway_command("/tmp/a;b,c `x` *.png").unwrap(),
            "output * bg \"'/tmp/a;b,c `x` *.png'\" fill"
        );
        // Backslashes are doubled for sway's unescaping.
        assert_eq!(
            sway_command("/tmp/a\\b.png").unwrap(),
            "output * bg \"'/tmp/a\\\\b.png'\" fill"
        );
        for hostile in [
            "/tmp/it's.png",
            "/tmp/say \"hi\".png",
            "/tmp/$(reboot).png",
            "/tmp/$HOME.png",
            "/tmp/a\nb.png",
        ] {
            assert!(sway_command(hostile).is_err(), "accepted: {hostile:?}");
        }
    }

    #[test]
    fn hyprpaper_requests_keep_the_path_in_one_argument() {
        let steps = hyprpaper_commands("/home/a b/pic.png").unwrap();
        assert_eq!(
            steps,
            vec![
                (
                    argv(&["hyprctl", "hyprpaper", "preload", "/home/a b/pic.png"]),
                    false
                ),
                (
                    argv(&["hyprctl", "hyprpaper", "wallpaper", ",/home/a b/pic.png"]),
                    true
                ),
                (argv(&["hyprctl", "hyprpaper", "unload", "unused"]), false),
            ]
        );
        assert!(hyprpaper_commands("/home/a,b/pic.png").is_err());
        assert!(hyprpaper_commands("/home/a\nb.png").is_err());
    }

    #[test]
    fn gsettings_gets_an_encoded_uri_in_one_argument() {
        let gnome = gsettings_commands("org.gnome.desktop.background", true, "/home/a b/it's.png");
        assert_eq!(
            gnome[0],
            argv(&[
                "gsettings",
                "set",
                "org.gnome.desktop.background",
                "picture-uri",
                "'file:///home/a%20b/it%27s.png'"
            ])
        );
        assert_eq!(gnome[1][3], "picture-uri-dark");
        assert_eq!(gnome[1][4], gnome[0][4]);
        assert_eq!(gnome.len(), 3);
        let cinnamon = gsettings_commands("org.cinnamon.desktop.background", false, "/p.png");
        assert_eq!(cinnamon.len(), 2);
        assert_eq!(cinnamon[1][3], "picture-options");
    }

    #[test]
    fn stored_names_are_portable() {
        assert_eq!(portable("it's \"a\",b$(c)"), "it_s _a__b_(c)");
        assert_eq!(portable("Montaña (1)+x@y-z_w.v"), "Montaña (1)+x@y-z_w.v");
        let dir = std::env::temp_dir().join(format!("xdpg-wall-name-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("dir");
        let source = dir.join("a'b,c$d.png");
        std::fs::write(&source, b"\x89PNG\r\n\x1a\n").expect("write");
        let stored = store(&source, &dir.join("out")).expect("store");
        assert_eq!(
            stored.file_name().and_then(|n| n.to_str()),
            Some("a_b_c_d.png")
        );
        assert!(sway_command(stored.to_str().unwrap()).is_ok());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_configured_command_comes_first() {
        let config = WallpaperConfig {
            command: Some(argv(&["set", "{path}"])),
            lock_command: None,
        };
        let session = Fake {
            programs: vec!["mandara"],
            mandara: true,
            ..Fake::default()
        };
        assert_eq!(
            desktop_backends(&config, &session),
            vec![Backend::Command(argv(&["set", "{path}"])), Backend::Mandara]
        );
    }

    #[test]
    fn mandara_needs_its_cli_and_a_running_shell() {
        let none = WallpaperConfig::default();
        let cli_only = Fake {
            programs: vec!["mandara"],
            ..Fake::default()
        };
        assert!(desktop_backends(&none, &cli_only).is_empty());
        let shell_only = Fake {
            mandara: true,
            ..Fake::default()
        };
        assert!(desktop_backends(&none, &shell_only).is_empty());
        let both = Fake {
            programs: vec!["mandara"],
            mandara: true,
            ..Fake::default()
        };
        assert_eq!(desktop_backends(&none, &both), vec![Backend::Mandara]);
    }

    #[test]
    fn autodetect_follows_the_session() {
        let none = WallpaperConfig::default();
        let backends = |session: Fake| desktop_backends(&none, &session);

        // A daemon has to answer, not just be installed.
        assert!(
            backends(Fake {
                programs: vec!["swww"],
                ..Fake::default()
            })
            .is_empty()
        );
        let sway = Fake {
            programs: vec!["swww", "awww"],
            working: vec!["swww query"],
            compositor: Some(Compositor::Sway),
            ..Fake::default()
        };
        assert_eq!(backends(sway), vec![Backend::Swww("swww"), Backend::Sway]);

        let hyprland = |hyprpaper| Fake {
            programs: vec!["hyprctl"],
            compositor: Some(Compositor::Hyprland),
            hyprpaper,
            ..Fake::default()
        };
        assert_eq!(backends(hyprland(true)), vec![Backend::Hyprpaper]);
        assert!(backends(hyprland(false)).is_empty());

        assert_eq!(
            backends(Fake {
                programs: vec!["plasma-apply-wallpaperimage"],
                desktops: "KDE",
                ..Fake::default()
            }),
            vec![Backend::Plasma]
        );
        let gnome = Fake {
            programs: vec!["gsettings"],
            desktops: "ubuntu:GNOME",
            ..Fake::default()
        };
        assert_eq!(
            backends(gnome),
            vec![Backend::Gsettings {
                schema: "org.gnome.desktop.background",
                dark: true
            }]
        );
        assert_eq!(
            backends(Fake {
                programs: vec!["gsettings"],
                desktops: "X-Cinnamon",
                ..Fake::default()
            }),
            vec![Backend::Gsettings {
                schema: "org.cinnamon.desktop.background",
                dark: false
            }]
        );
        // gsettings without a GNOME-like desktop, and niri on its own, offer nothing.
        assert!(
            backends(Fake {
                programs: vec!["gsettings"],
                desktops: "niri",
                compositor: Some(Compositor::Niri),
                ..Fake::default()
            })
            .is_empty()
        );
    }

    #[test]
    fn the_lock_screen_needs_a_command_or_mandara() {
        let mandara = Fake {
            programs: vec!["mandara", "swww"],
            working: vec!["swww query"],
            mandara: true,
            ..Fake::default()
        };
        let sway = Fake {
            compositor: Some(Compositor::Sway),
            ..Fake::default()
        };
        let command = WallpaperConfig {
            command: None,
            lock_command: Some(argv(&["lock", "{path}"])),
        };
        let none = WallpaperConfig::default();
        assert_eq!(
            lock_backend(&command, &mandara),
            Some(Lock::Command(argv(&["lock", "{path}"])))
        );
        assert_eq!(lock_backend(&none, &mandara), Some(Lock::Mandara));
        assert_eq!(lock_backend(&none, &sway), None);

        // Lock screen alone without a way: the request fails.
        assert!(plan(&none, &sway, Target::Lockscreen).is_err());
        // Both: the desktop is set, the lock screen is skipped.
        let planned = plan(&none, &sway, Target::Both).unwrap();
        assert_eq!(planned.desktop, vec![Backend::Sway]);
        assert_eq!(planned.lock, None);
        // Background only never involves the lock screen.
        let planned = plan(&command, &sway, Target::Background).unwrap();
        assert_eq!(planned.lock, None);
        // Lock screen only does not touch the desktop.
        let planned = plan(&command, &sway, Target::Lockscreen).unwrap();
        assert!(planned.desktop.is_empty());
        assert_eq!(planned.lock, Some(Lock::Command(argv(&["lock", "{path}"]))));
    }

    #[test]
    fn a_session_with_no_backend_fails_cleanly() {
        let none = WallpaperConfig::default();
        let niri = Fake {
            compositor: Some(Compositor::Niri),
            ..Fake::default()
        };
        assert!(plan(&none, &niri, Target::Background).is_err());
        assert!(plan(&none, &niri, Target::Both).is_err());
    }

    #[test]
    fn commands_report_their_errors_and_are_not_run_through_a_shell() {
        let marker = std::env::temp_dir().join(format!("xdpg-wall-sh-{}", std::process::id()));
        let hostile = format!("x; touch {}", marker.display());
        run(&argv(&["true", &hostile]), &[]).expect("true ignores its arguments");
        assert!(!marker.exists());
        let err = run(&argv(&["sh", "-c", "echo broken >&2; exit 3"]), &[]).unwrap_err();
        assert!(err.to_string().contains("broken"), "{err}");
        let missing = run(&argv(&["xdpg-no-such-program"]), &[]).unwrap_err();
        assert_eq!(missing.kind(), std::io::ErrorKind::NotFound);
        assert!(run(&[], &[]).is_err());
    }
}
