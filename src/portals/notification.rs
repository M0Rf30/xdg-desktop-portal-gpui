//! `org.freedesktop.impl.portal.Notification`: shows the notifications of sandboxed apps
//! through the session's `org.freedesktop.Notifications` server (Mandara) and carries the
//! user's clicks back to the apps.
//!
//! Every portal notification is mapped to one server notification, remembered by
//! `(app_id, id)`, so that re-adding replaces it and removing closes it. Portal buttons and
//! the default action become server actions under keys of our own; the server's
//! `ActionInvoked` / `NotificationReplied` signals are translated back into the portal's
//! `ActionInvoked(app_id, id, action, parameter)`, except for exported `app.` actions: those
//! are run through `org.freedesktop.Application.ActivateAction` on the app's bus name, which
//! also starts an app that has exited. Icon and sound files an app hands over
//! as file descriptors are copied to a private directory in `$XDG_RUNTIME_DIR` (the server
//! only takes paths) and deleted when the notification goes away or its popup expires.
//!
//! `display-hint`s map as far as the freedesktop protocol goes: `transient` and `persistent`
//! (`resident`, never `transient`) are hints of the specification, `tray` becomes a low
//! urgency. `hide-on-lock-screen` and `hide-content-on-lock-screen` have no counterpart in
//! the protocol itself; they become the `x-gnome-privacy-scope: user` hint, which servers that
//! implement the lock screen privacy convention (GNOME Shell and compatible ones) use to keep
//! the notification off the lock screen. The server owns the popups, so nothing is shown here
//! and no lock state is tracked. Rich text from `markup-body` is reduced to the three tags
//! the portal defines (`b`, `i`, `a href`) before it reaches the server.

use std::{
    collections::HashMap,
    fs::{DirBuilder, File, OpenOptions},
    io::{self, Write},
    os::{
        fd::{AsFd, BorrowedFd},
        unix::fs::{DirBuilderExt, FileExt, OpenOptionsExt},
    },
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, MutexGuard, OnceLock,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use futures::{
    StreamExt,
    executor::block_on,
    lock::Mutex as AsyncMutex,
    stream::{self, BoxStream},
};
use zbus::{
    Array, Connection, OwnedVariant, Proxy, Variant, names::WellKnownName,
    object_server::SignalEmitter,
};

use crate::{
    OBJECT_PATH,
    bridge::{Ui, unblock},
    desktop,
};

const SERVER: &str = "org.freedesktop.Notifications";
const SERVER_PATH: &str = "/org/freedesktop/Notifications";

/// Server action key of the default action (clicking the notification itself).
const DEFAULT_KEY: &str = "default";
/// Server action key of the inline reply field (KDE / GNOME convention, Mandara supports it).
const REPLY_KEY: &str = "inline-reply";
const REPLY_PURPOSE: &str = "im.reply-with-text";

/// `NotificationClosed` reason: the popup timed out.
const CLOSED_EXPIRED: u32 = 1;

/// How long a notification whose popup expired stays clickable in our table.
const EXPIRED_MAX_AGE: Duration = Duration::from_secs(24 * 60 * 60);
/// How many expired notifications are remembered at most.
const EXPIRED_MAX_COUNT: usize = 128;

/// Largest icon or sound file accepted from a descriptor.
const MAX_FILE: u64 = 64 * 1024 * 1024;

/// Categories the server understands (it passes `category` to its rules); the frontend
/// validates the names, the cellular ones make no sense on a desktop.
const CATEGORIES: &[&str] = &[
    "im.received",
    "alarm.ringing",
    "call.incoming",
    "call.ongoing",
    "call.unanswered",
    "weather.warning.extreme",
    "os.battery.low",
    "browser.web-notification",
];

/// Button purposes shown as plain buttons (we supply the labels) or the inline reply.
const BUTTON_PURPOSES: &[&str] = &[
    REPLY_PURPOSE,
    "call.accept",
    "call.decline",
    "call.hang-up",
    "call.enable-speakerphone",
    "call.disable-speakerphone",
];

/// What the server reports when the user acts on a notification.
enum Event {
    Action {
        id: u32,
        key: String,
    },
    Reply {
        id: u32,
        text: String,
    },
    Token {
        id: u32,
        token: String,
    },
    Closed {
        id: u32,
        reason: u32,
    },
    /// The server went away or was replaced: its ids mean nothing now.
    OwnerChanged,
}

/// What a server action key stands for.
struct Action {
    name: String,
    target: Option<OwnedVariant>,
}

/// A notification currently shown by the server.
struct Entry {
    server_id: u32,
    actions: HashMap<String, Action>,
    /// Files made for this notification, removed with it.
    files: Vec<PathBuf>,
    /// Activation token the server announced for the latest click.
    token: Option<String>,
    /// When the popup expired. The server keeps such a notification in its list, so its
    /// actions still work, but its files are gone and it is forgotten after a while.
    expired: Option<Instant>,
}

impl Entry {
    fn remove_files(&self) {
        remove_files(&self.files);
    }
}

/// Forgets the expired notifications older than `max_age`, then the oldest expired ones
/// beyond `cap`, so the table cannot grow without bound.
fn prune_expired(
    entries: &mut HashMap<(String, String), Entry>,
    now: Instant,
    max_age: Duration,
    cap: usize,
) {
    entries.retain(|_, e| {
        e.expired
            .is_none_or(|at| now.saturating_duration_since(at) <= max_age)
    });
    let mut expired: Vec<(Instant, (String, String))> = entries
        .iter()
        .filter_map(|(k, e)| Some((e.expired?, k.clone())))
        .collect();
    if expired.len() > cap {
        expired.sort_by_key(|(at, _)| *at);
        let excess = expired.len() - cap;
        for (_, key) in expired.into_iter().take(excess) {
            entries.remove(&key);
        }
    }
}

/// Bytes of icon and sound files currently kept for notifications.
static STORED: AtomicU64 = AtomicU64::new(0);

/// Most bytes of such files kept at once, so one app cannot fill the runtime directory
/// (tmpfs, so memory) by adding notifications that never expire.
const MAX_STORED: u64 = 128 * 1024 * 1024;

fn remove_files(files: &[PathBuf]) {
    for file in files {
        if let Ok(meta) = std::fs::metadata(file) {
            STORED.fetch_sub(meta.len(), Ordering::Relaxed);
        }
        if let Err(e) = std::fs::remove_file(file) {
            log::debug!("cannot remove {}: {e}", file.display());
        }
    }
}

/// Which call in progress for each `(app_id, id)` is the newest. zbus runs every method
/// call in its own task, and an add takes a while to prepare, so a later remove or add could
/// otherwise be overtaken by it. Only calls in progress are remembered.
#[derive(Default)]
struct Latest(Mutex<Calls>);

#[derive(Default)]
struct Calls {
    /// The number of the last call.
    last: u64,
    newest: HashMap<(String, String), u64>,
}

impl Latest {
    fn calls(&self) -> MutexGuard<'_, Calls> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Records a call for `key`, superseding the ones still in progress.
    fn begin(&self, key: (String, String)) -> Call<'_> {
        let mut calls = self.calls();
        calls.last += 1;
        let number = calls.last;
        calls.newest.insert(key.clone(), number);
        Call {
            latest: self,
            key,
            number,
        }
    }
}

struct Call<'a> {
    latest: &'a Latest,
    key: (String, String),
    number: u64,
}

impl Call<'_> {
    /// Whether no later call for the key has arrived. A later one that already finished has
    /// forgotten the key, which counts too.
    fn is_latest(&self) -> bool {
        self.latest.calls().newest.get(&self.key) == Some(&self.number)
    }
}

impl Drop for Call<'_> {
    fn drop(&mut self) {
        let mut calls = self.latest.calls();
        if calls.newest.get(&self.key) == Some(&self.number) {
            calls.newest.remove(&self.key);
        }
    }
}

struct Inner {
    connection: Connection,
    entries: AsyncMutex<HashMap<(String, String), Entry>>,
    latest: Latest,
    /// Private directory for icon and sound files, when there is a runtime directory.
    dir: Option<PathBuf>,
    counter: AtomicU64,
}

pub struct Portal {
    inner: OnceLock<Arc<Inner>>,
}

impl Portal {
    pub fn new(_ui: Ui) -> Self {
        Self {
            inner: OnceLock::new(),
        }
    }

    /// The shared state, created (with the signal listener) on first use because it needs
    /// the connection.
    fn inner(&self, connection: &Connection) -> &Arc<Inner> {
        self.inner.get_or_init(|| {
            let inner = Arc::new(Inner {
                connection: connection.clone(),
                entries: AsyncMutex::new(HashMap::new()),
                latest: Latest::default(),
                dir: private_dir(),
                counter: AtomicU64::new(0),
            });
            let listener = inner.clone();
            let spawned = std::thread::Builder::new()
                .name("notification-signals".into())
                .spawn(move || {
                    if let Err(e) = block_on(listen(listener)) {
                        log::warn!("notification server signals stopped: {e}");
                    }
                });
            if let Err(e) = spawned {
                log::warn!("cannot start the notification listener: {e}");
            }
            inner
        })
    }
}

/// `$XDG_RUNTIME_DIR/xdg-desktop-portal-gpui`, emptied: nothing in it outlives the process.
fn private_dir() -> Option<PathBuf> {
    let dir = PathBuf::from(std::env::var_os("XDG_RUNTIME_DIR")?).join("xdg-desktop-portal-gpui");
    if let Err(e) = DirBuilder::new().recursive(true).mode(0o700).create(&dir) {
        log::warn!("cannot create {}: {e}", dir.display());
        return None;
    }
    if let Ok(files) = std::fs::read_dir(&dir) {
        for file in files.flatten() {
            let _ = std::fs::remove_file(file.path());
        }
    }
    Some(dir)
}

fn server_proxy(connection: &Connection) -> impl Future<Output = zbus::Result<Proxy<'_>>> {
    Proxy::new(connection, SERVER, SERVER_PATH, SERVER)
}

// ---------------------------------------------------------------------------------------
// Notification content
// ---------------------------------------------------------------------------------------

/// What the server is told about a notification.
struct Prepared {
    app_name: String,
    icon: String,
    summary: String,
    body: String,
    actions: Vec<String>,
    hints: HashMap<&'static str, Variant<'static>>,
    show_as_new: bool,
    map: HashMap<String, Action>,
    files: Vec<PathBuf>,
}

/// The server's abilities that change how a notification is built.
struct Server {
    markup: bool,
    inline_reply: bool,
}

struct Button {
    label: Option<String>,
    action: String,
    target: Option<OwnedVariant>,
    purpose: Option<String>,
}

/// Strips the `v` wrappers around a value.
fn inner<'a, 'b>(v: &'a Variant<'b>) -> &'a Variant<'b> {
    match v {
        Variant::Variant(v) => inner(v),
        v => v,
    }
}

fn as_str<'a>(v: &'a Variant<'_>) -> Option<&'a str> {
    match inner(v) {
        Variant::Str(s) => Some(s.as_str()),
        _ => None,
    }
}

fn strings(v: &Variant<'_>) -> Vec<String> {
    match inner(v) {
        Variant::Array(a) => a
            .iter()
            .filter_map(|s| as_str(s).map(str::to_owned))
            .collect(),
        _ => Vec::new(),
    }
}

fn bytes(v: &Variant<'_>) -> Option<Vec<u8>> {
    match inner(v) {
        Variant::Array(a) => a
            .iter()
            .map(|b| match b {
                Variant::U8(b) => Some(*b),
                _ => None,
            })
            .collect(),
        _ => None,
    }
}

fn owned(v: &Variant<'_>) -> Option<OwnedVariant> {
    OwnedVariant::try_from(inner(v).try_clone().ok()?).ok()
}

/// Entries of an `a{sv}` value, by key.
fn dict<'a>(v: &'a Variant<'_>) -> HashMap<&'a str, &'a Variant<'a>> {
    match inner(v) {
        Variant::Dict(d) => d
            .iter()
            .filter_map(|(k, v)| Some((as_str(k)?, inner(v))))
            .collect(),
        _ => HashMap::new(),
    }
}

fn read_fd(fd: BorrowedFd<'_>) -> io::Result<Vec<u8>> {
    let file = File::from(fd.try_clone_to_owned()?);
    let len = file.metadata()?.len();
    if len > MAX_FILE {
        return Err(io::Error::other("file too large"));
    }
    let mut data = vec![0; len as usize];
    file.read_exact_at(&mut data, 0)?;
    Ok(data)
}

/// File extension for image data, from its magic bytes.
fn image_extension(data: &[u8]) -> &'static str {
    if data.starts_with(b"\x89PNG") {
        "png"
    } else if data.starts_with(&[0xFF, 0xD8, 0xFF]) {
        "jpg"
    } else if data.starts_with(b"GIF8") {
        "gif"
    } else if data.len() > 12 && &data[..4] == b"RIFF" && &data[8..12] == b"WEBP" {
        "webp"
    } else if data.starts_with(b"<?xml") || data.starts_with(b"<svg") {
        "svg"
    } else {
        "img"
    }
}

fn sound_extension(data: &[u8]) -> &'static str {
    if data.starts_with(b"OggS") {
        "ogg"
    } else if data.len() > 12 && &data[..4] == b"RIFF" && &data[8..12] == b"WAVE" {
        "wav"
    } else {
        "snd"
    }
}

/// Markup with tags dropped and entities decoded.
fn plain_text(markup: &str) -> String {
    let mut out = String::with_capacity(markup.len());
    let mut rest = markup;
    while let Some(i) = rest.find(['<', '&']) {
        out.push_str(&rest[..i]);
        rest = &rest[i..];
        if rest.starts_with('<') {
            match rest.find('>') {
                Some(end) => rest = &rest[end + 1..],
                None => {
                    out.push_str(rest);
                    return out;
                }
            }
        } else {
            let entity = entity(rest);
            match entity {
                Some((c, len)) => {
                    out.push(c);
                    rest = &rest[len..];
                }
                None => {
                    out.push('&');
                    rest = &rest[1..];
                }
            }
        }
    }
    out.push_str(rest);
    out
}

/// The character an entity at the start of `rest` (which begins with `&`) stands for, and the
/// byte length of the entity including `;`. Only the five predefined XML entities and
/// numeric references are known.
fn entity(rest: &str) -> Option<(char, usize)> {
    let end = rest.find(';')?;
    let name = &rest[1..end];
    let c = match name {
        "amp" => '&',
        "lt" => '<',
        "gt" => '>',
        "quot" => '"',
        "apos" => '\'',
        _ => {
            let number = name.strip_prefix('#')?;
            let code = match number.strip_prefix(['x', 'X']) {
                Some(hex) => u32::from_str_radix(hex, 16).ok()?,
                None => number.parse().ok()?,
            };
            char::from_u32(code)?
        }
    };
    Some((c, end + 1))
}

/// The value of the attribute `name` in the attribute text `attributes` of a tag, decoded.
fn attribute(attributes: &str, name: &str) -> Option<String> {
    let mut rest = attributes.trim_start();
    while !rest.is_empty() {
        let key_end = rest
            .find(|c: char| c == '=' || c.is_whitespace())
            .unwrap_or(rest.len());
        let key = &rest[..key_end];
        rest = rest[key_end..].trim_start();
        // A valueless attribute (`<a download href=…>`) is skipped, not the end of the list.
        let Some(after) = rest.strip_prefix('=') else {
            continue;
        };
        rest = after.trim_start();
        let Some(quote) = rest.chars().next().filter(|c| matches!(c, '"' | '\'')) else {
            // An unquoted value: skip it.
            let end = rest.find(char::is_whitespace).unwrap_or(rest.len());
            rest = rest[end..].trim_start();
            continue;
        };
        let close = rest[1..].find(quote)?;
        let value = &rest[1..1 + close];
        if key.eq_ignore_ascii_case(name) {
            return Some(plain_text(value));
        }
        rest = rest[close + 2..].trim_start();
    }
    None
}

/// Whether a link may be passed to the server: web and mail links only.
fn safe_href(href: &str) -> bool {
    let href = href.trim();
    ["http://", "https://", "mailto:"].iter().any(|scheme| {
        href.get(..scheme.len())
            .is_some_and(|p| p.eq_ignore_ascii_case(scheme))
    })
}

/// `markup` reduced to what the portal defines: `<b>`, `<i>` and `<a href>`. Any other tag
/// is dropped but its text kept, links with a scheme other than http, https or mailto lose
/// the link, text is escaped afresh, line breaks become spaces, and tags that are not
/// properly nested are closed or dropped, so the result is always well-formed.
fn sanitize_markup(markup: &str) -> String {
    let mut out = String::with_capacity(markup.len());
    let mut open: Vec<&'static str> = Vec::new();
    let mut rest = markup;
    while let Some(i) = rest.find(['<', '&']) {
        push_text(&mut out, &rest[..i]);
        rest = &rest[i..];
        if rest.starts_with('&') {
            match entity(rest) {
                Some((c, len)) => {
                    push_text(&mut out, c.encode_utf8(&mut [0; 4]));
                    rest = &rest[len..];
                }
                None => {
                    out.push_str("&amp;");
                    rest = &rest[1..];
                }
            }
            continue;
        }
        // A tag starts with its name (or `/`, `!`): `1 < 2 > 0` is text, not a tag.
        let opens_tag = rest[1..]
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphabetic() || c == '/' || c == '!');
        let Some(end) = tag_end(rest).filter(|_| opens_tag) else {
            out.push_str("&lt;");
            rest = &rest[1..];
            continue;
        };
        let tag = &rest[1..end];
        rest = &rest[end + 1..];
        let (closing, body) = match tag.strip_prefix('/') {
            Some(body) => (true, body),
            None => (false, tag),
        };
        let name_end = body
            .find(|c: char| c.is_whitespace() || c == '/')
            .unwrap_or(body.len());
        let name = body[..name_end].to_ascii_lowercase();
        let name: &'static str = match name.as_str() {
            "b" => "b",
            "i" => "i",
            "a" => "a",
            _ => continue,
        };
        if closing {
            if open.last() == Some(&name) {
                open.pop();
                out.push_str("</");
                out.push_str(name);
                out.push('>');
            }
        } else if body.ends_with('/') {
            // `<b/>` opens nothing.
        } else if name == "a" {
            let href = attribute(&body[name_end..], "href").filter(|h| safe_href(h));
            if let Some(href) = href {
                out.push_str("<a href=\"");
                out.push_str(&escape_markup(&href).replace('"', "&quot;"));
                out.push_str("\">");
                open.push(name);
            }
        } else {
            out.push('<');
            out.push_str(name);
            out.push('>');
            open.push(name);
        }
    }
    push_text(&mut out, rest);
    for name in open.into_iter().rev() {
        out.push_str("</");
        out.push_str(name);
        out.push('>');
    }
    out
}

/// The end of the tag at the start of `text`, skipping `>` inside quoted attribute values.
fn tag_end(text: &str) -> Option<usize> {
    let mut quote = None;
    for (i, c) in text.char_indices().skip(1) {
        match (quote, c) {
            (None, '>') => return Some(i),
            (None, '"' | '\'') => quote = Some(c),
            (Some(q), c) if c == q => quote = None,
            (None, '<') => return None,
            _ => {}
        }
    }
    None
}

/// Adds `text` escaped, with line breaks as spaces and other control characters dropped.
fn push_text(out: &mut String, text: &str) {
    for c in text.chars() {
        match c {
            '\n' | '\r' | '\t' => out.push(' '),
            c if c.is_control() => {}
            c => out.push_str(&escape_markup(c.encode_utf8(&mut [0; 4]))),
        }
    }
}

fn escape_markup(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            c => out.push(c),
        }
    }
    out
}

fn purpose_label(purpose: &str) -> Option<String> {
    Some(
        match purpose {
            REPLY_PURPOSE => rust_i18n::t!("notification.reply"),
            "call.accept" => rust_i18n::t!("notification.accept"),
            "call.decline" => rust_i18n::t!("notification.decline"),
            "call.hang-up" => rust_i18n::t!("notification.hang_up"),
            "call.enable-speakerphone" => rust_i18n::t!("notification.speaker_on"),
            "call.disable-speakerphone" => rust_i18n::t!("notification.speaker_off"),
            _ => return None,
        }
        .into_owned(),
    )
}

fn parse_buttons(v: &Variant<'_>) -> Vec<Button> {
    let Variant::Array(buttons) = inner(v) else {
        return Vec::new();
    };
    buttons
        .iter()
        .filter_map(|b| {
            let fields = dict(b);
            Some(Button {
                label: fields
                    .get("label")
                    .and_then(|v| as_str(v))
                    .map(str::to_owned),
                action: fields.get("action").and_then(|v| as_str(v))?.to_owned(),
                target: fields.get("target").and_then(|v| owned(v)),
                purpose: fields
                    .get("purpose")
                    .and_then(|v| as_str(v))
                    .map(str::to_owned),
            })
        })
        .collect()
}

/// `urgency` hint (0 low, 1 normal, 2 critical) of a portal priority.
fn urgency(priority: &str) -> u8 {
    match priority {
        "low" => 0,
        "urgent" => 2,
        _ => 1,
    }
}

/// The `transient`, `resident` and lock screen privacy hints of a notification's `display-hint`s. `persistent`
/// wins over `transient`: it asks for the notification to stay.
fn display_hints(display: &[String], hints: &mut HashMap<&'static str, Variant<'static>>) {
    let has = |hint: &str| display.iter().any(|d| d == hint);
    if has("transient") {
        hints.insert("transient", Variant::Bool(true));
    }
    if has("persistent") {
        hints.insert("resident", Variant::Bool(true));
        hints.insert("transient", Variant::Bool(false));
    }
    if has("hide-on-lock-screen") || has("hide-content-on-lock-screen") {
        hints.insert("x-gnome-privacy-scope", Variant::from("user"));
    }
}

/// Writes files for one notification into the private directory.
struct Files<'a> {
    dir: Option<&'a Path>,
    counter: &'a AtomicU64,
    made: Vec<PathBuf>,
}

impl Files<'_> {
    fn write(&mut self, data: &[u8], name: &str, extension: &str) -> Option<PathBuf> {
        let dir = self.dir?;
        let len = data.len() as u64;
        if STORED.fetch_add(len, Ordering::Relaxed) + len > MAX_STORED {
            STORED.fetch_sub(len, Ordering::Relaxed);
            log::warn!("too many notification files kept: dropping {name}");
            return None;
        }
        let n = self.counter.fetch_add(1, Ordering::Relaxed);
        let path = dir.join(format!("{n}-{name}.{extension}"));
        let result = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)
            .and_then(|mut f| f.write_all(data));
        match result {
            Ok(()) => {
                self.made.push(path.clone());
                Some(path)
            }
            Err(e) => {
                log::warn!("cannot write {}: {e}", path.display());
                STORED.fetch_sub(len, Ordering::Relaxed);
                let _ = std::fs::remove_file(&path);
                None
            }
        }
    }

    /// The icon of a serialized icon `(sv)`: the first themed name that exists (the first
    /// name when none does, as the server may know a theme we don't), or the path of an
    /// image file written from the bytes or descriptor.
    fn icon(&mut self, v: &Variant<'_>) -> Option<String> {
        let v = inner(v);
        let Variant::Structure(s) = v else {
            return as_str(v).map(str::to_owned);
        };
        let [kind, payload] = s.fields() else {
            return None;
        };
        let payload = inner(payload);
        match as_str(kind)? {
            "themed" => {
                let names = strings(payload);
                names
                    .iter()
                    .find(|n| desktop::icon_path(n, 48).is_some())
                    .or(names.first())
                    .cloned()
            }
            "bytes" => {
                let data = bytes(payload)?;
                let path = self.write(&data, "icon", image_extension(&data))?;
                Some(path.to_string_lossy().into_owned())
            }
            "file-descriptor" => {
                let Variant::Fd(fd) = payload else {
                    return None;
                };
                let data = read_fd(fd.as_fd())
                    .inspect_err(|e| log::warn!("cannot read the icon: {e}"))
                    .ok()?;
                let path = self.write(&data, "icon", image_extension(&data))?;
                Some(path.to_string_lossy().into_owned())
            }
            other => {
                log::debug!("unsupported icon {other}");
                None
            }
        }
    }

    /// Sets the sound hints for a serialized sound.
    fn sound(&mut self, v: &Variant<'_>, hints: &mut HashMap<&'static str, Variant<'static>>) {
        let v = inner(v);
        match v {
            Variant::Str(s) if s.as_str() == "silent" => {
                hints.insert("suppress-sound", Variant::Bool(true));
            }
            Variant::Structure(s) => {
                let [kind, payload] = s.fields() else { return };
                if !matches!(as_str(kind), Some("file-descriptor" | "file")) {
                    return;
                }
                let Variant::Fd(fd) = inner(payload) else {
                    return;
                };
                match read_fd(fd.as_fd()) {
                    Ok(data) => {
                        if let Some(path) = self.write(&data, "sound", sound_extension(&data)) {
                            hints.insert(
                                "sound-file",
                                Variant::from(path.to_string_lossy().into_owned()),
                            );
                        }
                    }
                    Err(e) => log::warn!("cannot read the sound: {e}"),
                }
            }
            _ => {}
        }
    }
}

/// Translates a portal notification into what `Notify` takes. Runs off the bus thread: it
/// reads desktop files, the icon theme and file descriptors.
fn prepare(
    inner_state: &Inner,
    server: &Server,
    app_id: &str,
    options: &HashMap<String, OwnedVariant>,
) -> Prepared {
    let info = desktop::app_info(app_id);
    let get = |key: &str| options.get(key).map(|v| &**v);
    let mut files = Files {
        dir: inner_state.dir.as_deref(),
        counter: &inner_state.counter,
        made: Vec::new(),
    };
    let mut hints: HashMap<&'static str, Variant<'static>> = HashMap::new();

    let summary = get("title").and_then(as_str).unwrap_or_default().to_owned();
    let plain = get("body").and_then(as_str);
    let markup = get("markup-body").and_then(as_str);
    let body = match (server.markup, markup, plain) {
        (true, Some(m), _) => sanitize_markup(m),
        (true, None, Some(p)) => escape_markup(p),
        (false, _, Some(p)) => p.to_owned(),
        (false, Some(m), None) => plain_text(m),
        (_, None, None) => String::new(),
    };

    let mut icon = get("icon").and_then(|v| files.icon(v));
    if icon.is_none() {
        icon = info.icon.as_ref().map(|p| p.to_string_lossy().into_owned());
    }

    if !app_id.is_empty() {
        hints.insert("desktop-entry", Variant::from(app_id.to_owned()));
    }
    if let Some(category) = get("category").and_then(as_str) {
        hints.insert("category", Variant::from(category.to_owned()));
    }
    let priority = get("priority").and_then(as_str);
    let display: Vec<String> = get("display-hint").map(strings).unwrap_or_default();
    let has = |hint: &str| display.iter().any(|d| d == hint);
    // The server has no "tray only" mode: a low urgency is the closest it has to a quiet
    // notification, unless the app picked a priority itself.
    let level = match priority {
        Some(p) => Some(urgency(p)),
        None if has("tray") => Some(0),
        None => None,
    };
    if let Some(level) = level {
        hints.insert("urgency", Variant::U8(level));
    }
    display_hints(&display, &mut hints);
    if let Some(sound) = get("sound") {
        files.sound(sound, &mut hints);
    }

    let mut actions = Vec::new();
    let mut map = HashMap::new();
    if let Some(name) = get("default-action").and_then(as_str) {
        actions.push(DEFAULT_KEY.to_owned());
        actions.push(String::new());
        map.insert(
            DEFAULT_KEY.to_owned(),
            Action {
                name: name.to_owned(),
                target: get("default-action-target").and_then(owned),
            },
        );
    }
    let buttons = get("buttons").map(parse_buttons).unwrap_or_default();
    for (i, button) in buttons.into_iter().enumerate() {
        // A custom alert is a sound request for the server, not a button.
        if button.purpose.as_deref() == Some("system.custom-alert") {
            continue;
        }
        let reply = button.purpose.as_deref() == Some(REPLY_PURPOSE);
        let key = if reply {
            if !server.inline_reply || map.contains_key(REPLY_KEY) {
                continue;
            }
            REPLY_KEY.to_owned()
        } else {
            format!("button-{i}")
        };
        let Some(label) = button
            .label
            .filter(|l| !l.is_empty())
            .or_else(|| button.purpose.as_deref().and_then(purpose_label))
        else {
            continue;
        };
        actions.push(key.clone());
        actions.push(label);
        map.insert(
            key,
            Action {
                name: button.action,
                target: button.target,
            },
        );
    }

    Prepared {
        app_name: if app_id.is_empty() {
            rust_i18n::t!("notification.application").into_owned()
        } else {
            info.name
        },
        icon: icon.unwrap_or_default(),
        summary,
        body,
        actions,
        hints,
        show_as_new: has("show-as-new"),
        map,
        files: files.made,
    }
}

// ---------------------------------------------------------------------------------------
// Server signals
// ---------------------------------------------------------------------------------------

/// Listens to the server for as long as the process lives.
async fn listen(inner: Arc<Inner>) -> zbus::Result<()> {
    let proxy = server_proxy(&inner.connection).await?;
    let action: BoxStream<Event> = proxy
        .receive_signal("ActionInvoked")
        .await?
        .filter_map(|m| async move {
            let (id, key) = m.body().deserialize::<(u32, String)>().ok()?;
            Some(Event::Action { id, key })
        })
        .boxed();
    let reply: BoxStream<Event> = proxy
        .receive_signal("NotificationReplied")
        .await?
        .filter_map(|m| async move {
            let (id, text) = m.body().deserialize::<(u32, String)>().ok()?;
            Some(Event::Reply { id, text })
        })
        .boxed();
    let token: BoxStream<Event> = proxy
        .receive_signal("ActivationToken")
        .await?
        .filter_map(|m| async move {
            let (id, token) = m.body().deserialize::<(u32, String)>().ok()?;
            Some(Event::Token { id, token })
        })
        .boxed();
    let closed: BoxStream<Event> = proxy
        .receive_signal("NotificationClosed")
        .await?
        .filter_map(|m| async move {
            let (id, reason) = m.body().deserialize::<(u32, u32)>().ok()?;
            Some(Event::Closed { id, reason })
        })
        .boxed();
    let owner: BoxStream<Event> = proxy
        .receive_owner_changed()
        .await?
        .map(|_| Event::OwnerChanged)
        .boxed();

    let mut events = stream::select_all([action, reply, token, closed, owner]);
    while let Some(event) = events.next().await {
        handle(&inner, event).await;
    }
    Ok(())
}

/// The notification the server knows as `id`, with its `(app_id, id)` key.
fn found(
    entries: &mut HashMap<(String, String), Entry>,
    id: u32,
) -> Option<((String, String), &mut Entry)> {
    entries
        .iter_mut()
        .find(|(_, e)| e.server_id == id)
        .map(|(k, e)| (k.clone(), e))
}

async fn handle(inner: &Inner, event: Event) {
    let mut entries = inner.entries.lock().await;
    log::debug!(
        "notification server event: {}",
        match &event {
            Event::Action { id, key } => format!("action {key} of {id}"),
            Event::Reply { id, .. } => format!("reply to {id}"),
            Event::Token { id, .. } => format!("activation token for {id}"),
            Event::Closed { id, reason } => format!("{id} closed ({reason})"),
            Event::OwnerChanged => "server owner changed".to_owned(),
        }
    );
    match event {
        Event::OwnerChanged => {
            for entry in entries.values() {
                entry.remove_files();
            }
            entries.clear();
        }
        // An expired popup stays in the server's notification list, where the user can still
        // click it, so its actions are kept for a while. Its files are not: the server has
        // had its chance to read them.
        Event::Closed {
            id,
            reason: CLOSED_EXPIRED,
        } => {
            if let Some((_, entry)) = found(&mut entries, id) {
                entry.remove_files();
                entry.files.clear();
                entry.expired = Some(Instant::now());
            }
            prune_expired(
                &mut entries,
                Instant::now(),
                EXPIRED_MAX_AGE,
                EXPIRED_MAX_COUNT,
            );
        }
        Event::Closed { id, .. } => {
            if let Some((key, _)) = found(&mut entries, id)
                && let Some(entry) = entries.remove(&key)
            {
                entry.remove_files();
            }
        }
        Event::Token { id, token } => {
            if let Some((_, entry)) = found(&mut entries, id) {
                entry.token = Some(token);
            }
        }
        Event::Action { id, key } => {
            let Some(((app_id, notification), entry)) = found(&mut entries, id) else {
                return;
            };
            let Some(action) = entry.actions.get(&key) else {
                log::debug!("server action {key} of notification {notification} is unknown");
                return;
            };
            let token = entry.token.take();
            let click = click(&app_id, action, token, None);
            drop(entries);
            deliver(inner, &app_id, &notification, click).await;
        }
        Event::Reply { id, text } => {
            let Some(((app_id, notification), entry)) = found(&mut entries, id) else {
                return;
            };
            let Some(action) = entry.actions.get(REPLY_KEY) else {
                return;
            };
            let token = entry.token.take();
            let click = click(&app_id, action, token, Some(text));
            drop(entries);
            deliver(inner, &app_id, &notification, click).await;
        }
    }
}

/// Where a click on an action goes.
enum Click<'a> {
    /// `ActivateAction` of the app's `org.freedesktop.Application`, for an exported action.
    Activate {
        /// The action's name without `app.`.
        action: String,
        /// The target, then the reply text, when there are.
        parameters: Vec<OwnedVariant>,
        platform: HashMap<&'a str, Variant<'static>>,
    },
    /// The portal's `ActionInvoked` signal.
    Signal {
        action: String,
        /// The target (when there is one), the platform data, and the reply text of a reply
        /// button.
        parameters: Vec<OwnedVariant>,
    },
}

/// What acting on `action` of a notification of `app_id` sends, with the activation token
/// the server gave. An `app.` action of an app whose id is no bus name can only be signalled.
fn click(
    app_id: &str,
    action: &Action,
    token: Option<String>,
    reply: Option<String>,
) -> Click<'static> {
    let exported = action
        .name
        .strip_prefix("app.")
        .filter(|_| WellKnownName::try_from(app_id).is_ok());
    let mut platform: HashMap<&'static str, Variant<'static>> = HashMap::new();
    if let Some(token) = token {
        // GTK before 4.10 reads the older key.
        if exported.is_some() {
            platform.insert("desktop-startup-id", Variant::from(token.clone()));
        }
        platform.insert("activation-token", Variant::from(token));
    }
    let mut parameters: Vec<OwnedVariant> = action
        .target
        .as_ref()
        .and_then(|t| t.try_clone().ok())
        .into_iter()
        .collect();
    let reply = reply.and_then(|text| OwnedVariant::try_from(Variant::from(text)).ok());
    match exported {
        Some(name) => {
            parameters.extend(reply);
            Click::Activate {
                action: name.to_owned(),
                parameters,
                platform,
            }
        }
        None => {
            parameters.extend(OwnedVariant::try_from(Variant::new(platform)).ok());
            parameters.extend(reply);
            Click::Signal {
                action: action.name.clone(),
                parameters,
            }
        }
    }
}

async fn deliver(inner: &Inner, app_id: &str, id: &str, click: Click<'_>) {
    let result = async {
        match click {
            Click::Activate {
                action,
                parameters,
                platform,
            } => {
                let proxy = Proxy::new(
                    &inner.connection,
                    app_id,
                    desktop::application_path(app_id),
                    "org.freedesktop.Application",
                )
                .await?;
                // Not waited for: starting an app must not hold up the other signals.
                proxy
                    .call_noreply("ActivateAction", &(action, parameters, platform))
                    .await
            }
            Click::Signal { action, parameters } => {
                let emitter = SignalEmitter::new(&inner.connection, OBJECT_PATH)?;
                Portal::action_invoked(&emitter, app_id, id, &action, &parameters).await
            }
        }
    }
    .await;
    if let Err(e) = result {
        log::warn!("cannot deliver the action of {app_id}/{id}: {e}");
    }
}

// ---------------------------------------------------------------------------------------
// Interface
// ---------------------------------------------------------------------------------------

fn failed(e: impl std::fmt::Display) -> zbus::fdo::Error {
    zbus::fdo::Error::Failed(e.to_string())
}

#[zbus::interface(name = "org.freedesktop.impl.portal.Notification")]
impl Portal {
    async fn add_notification(
        &self,
        #[zbus(connection)] connection: &Connection,
        app_id: String,
        id: String,
        notification: HashMap<String, OwnedVariant>,
    ) -> zbus::fdo::Result<()> {
        let inner = self.inner(connection).clone();
        // Before the first await, so calls are numbered in the order they arrive.
        let call = inner.latest.begin((app_id.clone(), id.clone()));
        let proxy = server_proxy(&inner.connection).await.map_err(failed)?;
        let capabilities: Vec<String> = proxy.call("GetCapabilities", &()).await.map_err(failed)?;
        let server = Server {
            markup: capabilities.iter().any(|c| c == "body-markup"),
            inline_reply: capabilities.iter().any(|c| c == "inline-reply"),
        };

        let prepared = {
            let inner = inner.clone();
            let app_id = app_id.clone();
            unblock(move || prepare(&inner, &server, &app_id, &notification)).await
        };
        let Prepared {
            app_name,
            icon,
            summary,
            body,
            actions,
            hints,
            show_as_new,
            map,
            files,
        } = prepared;

        let key = (app_id, id);
        let mut entries = inner.entries.lock().await;
        if !call.is_latest() {
            remove_files(&files);
            return Ok(());
        }
        prune_expired(
            &mut entries,
            Instant::now(),
            EXPIRED_MAX_AGE,
            EXPIRED_MAX_COUNT,
        );
        let previous = entries.remove(&key);
        let replaces = match &previous {
            Some(p) if !show_as_new => p.server_id,
            _ => 0,
        };
        let sent: zbus::Result<u32> = proxy
            .call(
                "Notify",
                &(
                    app_name, replaces, icon, summary, body, actions, hints, -1_i32,
                ),
            )
            .await;
        let server_id = match sent {
            Ok(server_id) => server_id,
            Err(e) => {
                remove_files(&files);
                if let Some(previous) = previous {
                    entries.insert(key, previous);
                }
                return Err(failed(e));
            }
        };
        if let Some(previous) = previous {
            if replaces == 0 {
                let closed: zbus::Result<()> =
                    proxy.call("CloseNotification", &previous.server_id).await;
                if let Err(e) = closed {
                    log::debug!("cannot close the replaced notification: {e}");
                }
            }
            previous.remove_files();
        }
        entries.insert(
            key,
            Entry {
                server_id,
                actions: map,
                files,
                token: None,
                expired: None,
            },
        );
        Ok(())
    }

    async fn remove_notification(
        &self,
        #[zbus(connection)] connection: &Connection,
        app_id: String,
        id: String,
    ) -> zbus::fdo::Result<()> {
        let inner = self.inner(connection).clone();
        let key = (app_id, id);
        let call = inner.latest.begin(key.clone());
        let entry = {
            let mut entries = inner.entries.lock().await;
            // A later add must not lose what it showed.
            if !call.is_latest() {
                return Ok(());
            }
            entries.remove(&key)
        };
        let Some(entry) = entry else { return Ok(()) };
        entry.remove_files();
        let proxy = server_proxy(&inner.connection).await.map_err(failed)?;
        let closed: zbus::Result<()> = proxy.call("CloseNotification", &entry.server_id).await;
        if let Err(e) = closed {
            log::debug!("cannot close notification {}: {e}", entry.server_id);
        }
        Ok(())
    }

    /// Categories and button purposes this server (and this backend) understands.
    #[zbus(property)]
    fn supported_options(&self) -> HashMap<String, OwnedVariant> {
        let list = |items: &[&str]| {
            let array = Array::from(items.iter().map(|s| s.to_string()).collect::<Vec<_>>());
            OwnedVariant::try_from(Variant::Array(array)).ok()
        };
        [
            ("category", list(CATEGORIES)),
            ("button-purpose", list(BUTTON_PURPOSES)),
        ]
        .into_iter()
        .filter_map(|(k, v)| Some((k.to_owned(), v?)))
        .collect()
    }

    #[zbus(property, name = "version")]
    fn version(&self) -> u32 {
        2
    }

    #[zbus(signal)]
    async fn action_invoked(
        emitter: &SignalEmitter<'_>,
        app_id: &str,
        id: &str,
        action: &str,
        parameter: &[OwnedVariant],
    ) -> zbus::Result<()>;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn markup_is_reduced_to_text() {
        assert_eq!(
            plain_text("a <b>bold</b> &amp; <a href=\"x\">link</a> &lt;3 &unknown; &"),
            "a bold & link <3 &unknown; &"
        );
    }

    #[test]
    fn plain_text_survives_a_markup_server() {
        let text = "1 < 2 && 3 > 2";
        assert_eq!(plain_text(&escape_markup(text)), text);
    }

    #[test]
    fn markup_keeps_only_the_portal_tags() {
        assert_eq!(
            sanitize_markup("<b>a</b> <i>b</i> <a href=\"https://x.org/?a=1&amp;b=2\">c</a>"),
            "<b>a</b> <i>b</i> <a href=\"https://x.org/?a=1&amp;b=2\">c</a>"
        );
        assert_eq!(
            sanitize_markup("<script>x()</script><img src=x onerror=y>a<br/>b<span>c</span>"),
            "x()abc"
        );
        assert_eq!(sanitize_markup("a\nb\r\nc"), "a b  c");
    }

    #[test]
    fn markup_text_is_escaped_afresh() {
        assert_eq!(sanitize_markup("1 < 2 && 3"), "1 &lt; 2 &amp;&amp; 3");
        assert_eq!(
            sanitize_markup("1 < 2 && 3 > 2"),
            "1 &lt; 2 &amp;&amp; 3 &gt; 2"
        );
        assert_eq!(
            sanitize_markup("&lt;b&gt;x&lt;/b&gt;"),
            "&lt;b&gt;x&lt;/b&gt;"
        );
        assert_eq!(sanitize_markup("&#60;i&#x3e;"), "&lt;i&gt;");
        assert_eq!(sanitize_markup("a<b"), "a&lt;b");
    }

    #[test]
    fn markup_links_are_checked_and_quoted() {
        assert_eq!(
            sanitize_markup("<a href=\"javascript:alert(1)\">x</a>"),
            "x"
        );
        assert_eq!(sanitize_markup("<a href=\"file:///etc/passwd\">x</a>"), "x");
        assert_eq!(sanitize_markup("<a>x</a>"), "x");
        assert_eq!(
            sanitize_markup("<a href='https://x.org/\"onclick=\"y'>x</a>"),
            "<a href=\"https://x.org/&quot;onclick=&quot;y\">x</a>"
        );
        assert_eq!(
            sanitize_markup("<a title=\"a>b\" href=\"mailto:me@x.org\">m</a>"),
            "<a href=\"mailto:me@x.org\">m</a>"
        );
    }

    #[test]
    fn markup_is_always_balanced() {
        assert_eq!(sanitize_markup("<b>a<i>b"), "<b>a<i>b</i></b>");
        assert_eq!(sanitize_markup("a</b>b</i>"), "ab");
        assert_eq!(sanitize_markup("<b>a</i>b</b>"), "<b>ab</b>");
        assert_eq!(sanitize_markup("<B>a</B>"), "<b>a</b>");
    }

    #[test]
    fn persistent_is_resident_and_not_transient() {
        let hints = |names: &[&str]| {
            let display: Vec<String> = names.iter().map(|s| s.to_string()).collect();
            let mut hints = HashMap::new();
            display_hints(&display, &mut hints);
            let mut keys: Vec<_> = hints
                .iter()
                .map(|(k, v)| (*k, matches!(v, Variant::Bool(true))))
                .collect();
            keys.sort();
            keys
        };
        assert_eq!(hints(&["transient"]), [("transient", true)]);
        assert_eq!(
            hints(&["persistent"]),
            [("resident", true), ("transient", false)]
        );
        assert_eq!(
            hints(&["persistent", "transient"]),
            [("resident", true), ("transient", false)]
        );
        let mut hidden = HashMap::new();
        display_hints(&["hide-content-on-lock-screen".to_owned()], &mut hidden);
        assert!(
            matches!(&hidden["x-gnome-privacy-scope"], Variant::Str(s) if s.as_str() == "user")
        );
    }

    fn entry(expired: Option<Instant>) -> Entry {
        Entry {
            server_id: 0,
            actions: HashMap::new(),
            files: Vec::new(),
            token: None,
            expired,
        }
    }

    #[test]
    fn expired_notifications_are_bounded_by_age_and_count() {
        let now = Instant::now();
        let ago = |s| now.checked_sub(Duration::from_secs(s)).unwrap();
        let key = |n: u32| (String::from("app"), n.to_string());
        let mut entries = HashMap::new();
        entries.insert(key(0), entry(None));
        entries.insert(key(1), entry(Some(ago(1000))));
        entries.insert(key(2), entry(Some(ago(30))));
        entries.insert(key(3), entry(Some(ago(20))));
        entries.insert(key(4), entry(Some(ago(10))));
        prune_expired(&mut entries, now, Duration::from_secs(100), 2);
        let mut kept: Vec<_> = entries.keys().map(|k| k.1.clone()).collect();
        kept.sort();
        assert_eq!(kept, ["0", "3", "4"]);
    }

    #[test]
    fn only_the_newest_call_for_a_notification_applies() {
        let latest = Latest::default();
        let key = |id: &str| (String::from("app"), id.to_owned());
        let first = latest.begin(key("1"));
        let other = latest.begin(key("2"));
        assert!(first.is_latest());
        let second = latest.begin(key("1"));
        assert!(!first.is_latest() && second.is_latest() && other.is_latest());
        // The newer call finishing first does not revive the older one.
        drop(second);
        assert!(!first.is_latest());
        drop(first);
        drop(other);
        assert!(latest.calls().newest.is_empty());
    }

    #[test]
    fn exported_actions_activate_the_app() {
        let value = |s: &str| OwnedVariant::try_from(Variant::from(s)).expect("a string");
        let strings = |p: &[OwnedVariant]| -> Vec<Option<String>> {
            p.iter().map(|v| as_str(v).map(str::to_owned)).collect()
        };
        let action = |name: &str| Action {
            name: name.to_owned(),
            target: Some(value("chat")),
        };
        let Click::Activate {
            action: name,
            parameters,
            platform,
        } = click(
            "org.example.App",
            &action("app.open"),
            Some("t".into()),
            Some("hi".into()),
        )
        else {
            panic!("not activated");
        };
        assert_eq!(name, "open");
        assert_eq!(
            strings(&parameters),
            [Some("chat".into()), Some("hi".into())]
        );
        assert!(platform.contains_key("activation-token"));

        for (app, name) in [("org.example.App", "open"), ("nodots", "app.open")] {
            let Click::Signal {
                action: sent,
                parameters,
            } = click(app, &action(name), None, Some("hi".into()))
            else {
                panic!("{app} {name} was activated");
            };
            assert_eq!(sent, name);
            // Target, platform data, reply.
            assert_eq!(
                strings(&parameters),
                [Some("chat".into()), None, Some("hi".into())]
            );
        }
    }

    #[test]
    fn priorities_map_to_urgency_levels() {
        assert_eq!(
            ["low", "normal", "high", "urgent"].map(urgency),
            [0, 1, 1, 2]
        );
    }
}
