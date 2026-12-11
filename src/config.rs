//! The configuration behind the Settings and Lockdown portals.
//!
//! The user's file is `$XDG_CONFIG_HOME/xdg-desktop-portal-gpui/config.toml`. On top of it the
//! appearance follows the Mandara shell (`$XDG_CONFIG_HOME/mandara`) while the file leaves a
//! value unset, so switching Mandara between dark and light reaches every application through
//! `org.freedesktop.appearance`; its palette, fonts, text scale and cursor are published as
//! `io.github.m0rf30.Palette` and derived `org.gnome.desktop.interface` keys.
//!
//! Everything is combined into one immutable [`Snapshot`]. A watcher thread reloads it when any
//! source changes (debounced), keeps the last good user file when the new text does not parse,
//! and wakes the followers registered with [`follow`] once the D-Bus connection is known.

use std::{
    collections::BTreeMap,
    fs, io,
    path::{Path, PathBuf},
    sync::{Arc, LazyLock, Mutex, MutexGuard, PoisonError},
    time::Duration,
};

use futures::{StreamExt, channel::mpsc};
use notify::{EventKind, RecursiveMode, Watcher};
use zbus::{Array, Connection, Dict, Signature, Variant};

/// The only namespace the Settings portal documents.
pub const APPEARANCE: &str = "org.freedesktop.appearance";

/// Fonts, cursor and text scale, derived from Mandara's `config.toml`.
pub const INTERFACE: &str = "org.gnome.desktop.interface";

/// Mandara's colours as `#rrggbb[aa]` strings, for the applications that draw their own UI.
pub const PALETTE: &str = "io.github.m0rf30.Palette";

/// Palette key and the `@define-color` of Mandara's `mandara-colors.css` it comes from.
const PALETTE_KEYS: [(&str, &str); 12] = [
    ("bg", "window_bg_color"),
    ("fg", "window_fg_color"),
    ("panel", "sidebar_bg_color"),
    ("surface", "card_bg_color"),
    ("surface-raised", "popover_bg_color"),
    ("titlebar", "headerbar_bg_color"),
    ("border", "borders"),
    ("accent", "accent_bg_color"),
    ("accent-fg", "accent_fg_color"),
    ("success", "success_color"),
    ("warning", "warning_color"),
    ("error", "error_color"),
];

/// Point size appended to the font names Mandara configures.
const FONT_SIZE: u32 = 11;

/// How long the sources must stay quiet before a reload: editors and Mandara write in bursts.
const DEBOUNCE: Duration = Duration::from_millis(200);

/// `namespace -> key -> value`, the shape of `ReadAll`.
pub type Namespaces = BTreeMap<String, BTreeMap<String, Variant<'static>>>;

/// The `[lockdown]` table: one flag per `org.freedesktop.impl.portal.Lockdown` property.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Lockdown {
    pub disable_printing: bool,
    pub disable_save_to_disk: bool,
    pub disable_application_handlers: bool,
    pub disable_location: bool,
    pub disable_camera: bool,
    pub disable_microphone: bool,
    pub disable_sound_output: bool,
}

impl Lockdown {
    /// The flag a `[lockdown]` key names.
    fn slot(&mut self, key: &str) -> Option<&mut bool> {
        Some(match key {
            "disable-printing" => &mut self.disable_printing,
            "disable-save-to-disk" => &mut self.disable_save_to_disk,
            "disable-application-handlers" => &mut self.disable_application_handlers,
            "disable-location" => &mut self.disable_location,
            "disable-camera" => &mut self.disable_camera,
            "disable-microphone" => &mut self.disable_microphone,
            "disable-sound-output" => &mut self.disable_sound_output,
            _ => return None,
        })
    }
}

/// Everything the portals serve, at one point in time.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Snapshot {
    pub settings: Namespaces,
    pub lockdown: Lockdown,
}

/// The current snapshot.
pub fn snapshot() -> Arc<Snapshot> {
    hub().state().snapshot.clone()
}

/// Snapshots as they change, for one follower.
pub struct Changes {
    wake: mpsc::UnboundedReceiver<()>,
    last: Arc<Snapshot>,
}

impl Changes {
    /// Waits for the next snapshot that differs from the previous one and returns
    /// `(previous, new)`. Several quick reloads coalesce into one step.
    pub async fn next(&mut self) -> Option<(Arc<Snapshot>, Arc<Snapshot>)> {
        loop {
            self.wake.next().await?;
            while self.wake.try_recv().is_ok() {}
            let new = snapshot();
            if *new != *self.last {
                let old = std::mem::replace(&mut self.last, new.clone());
                return Some((old, new));
            }
        }
    }
}

type Starter = Box<dyn FnOnce(Connection) + Send>;

#[derive(Default)]
struct Attach {
    connection: Option<Connection>,
    pending: Vec<Starter>,
}

/// Registers `task` to run on a thread of its own, with the changes since this call, once the
/// bus connection is known ([`attach`]). Call it while the portals are being built.
pub fn follow<Fut>(task: impl FnOnce(Connection, Changes) -> Fut + Send + 'static)
where
    Fut: Future<Output = ()>,
{
    let hub = hub();
    let (tx, wake) = mpsc::unbounded();
    let changes = {
        let mut state = hub.state();
        state.subscribers.push(tx);
        Changes {
            wake,
            last: state.snapshot.clone(),
        }
    };
    let start: Starter = Box::new(move |connection| {
        std::thread::spawn(move || futures::executor::block_on(task(connection, changes)));
    });
    let mut attach = lock(&hub.attach);
    match attach.connection.clone() {
        Some(connection) => {
            drop(attach);
            start(connection);
        }
        None => attach.pending.push(start),
    }
}

/// Hands over the bus connection; the first call starts the registered followers. Any method
/// of the portals that learns the connection may call it, every time.
pub fn attach(connection: &Connection) {
    let mut attach = lock(&hub().attach);
    if attach.connection.is_some() {
        return;
    }
    attach.connection = Some(connection.clone());
    let pending = std::mem::take(&mut attach.pending);
    drop(attach);
    for start in pending {
        start(connection.clone());
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

// --- the user's file -------------------------------------------------------------------------

/// The user's file; every `Option` is a value they may leave to the desktop.
#[derive(Clone, Debug, PartialEq)]
struct UserConfig {
    /// `false` ignores Mandara: unset values fall back to "no preference".
    follow_mandara: bool,
    color_scheme: Option<u32>,
    accent: Option<[f64; 3]>,
    contrast: Option<u32>,
    reduced_motion: Option<u32>,
    extra: Namespaces,
    lockdown: Lockdown,
}

impl Default for UserConfig {
    /// What a missing file means: everything follows the desktop.
    fn default() -> Self {
        Self {
            follow_mandara: true,
            color_scheme: None,
            accent: None,
            contrast: None,
            reduced_motion: None,
            extra: Namespaces::new(),
            lockdown: Lockdown::default(),
        }
    }
}

/// Parses the text of `config.toml`. A value of the wrong type or range is an error, so a typo
/// keeps the last good configuration instead of silently applying half of the file.
fn parse_user(text: &str) -> Result<UserConfig, String> {
    let table: toml::Table = text.parse().map_err(|e: toml::de::Error| e.to_string())?;
    let mut user = UserConfig::default();
    for (section, value) in &table {
        match section.as_str() {
            "appearance" => parse_appearance(as_table(section, value)?, &mut user)?,
            "settings" => parse_settings(as_table(section, value)?, &mut user)?,
            "lockdown" => parse_lockdown(as_table(section, value)?, &mut user)?,
            other => log::warn!("config: ignoring unknown section [{other}]"),
        }
    }
    Ok(user)
}

fn as_table<'a>(what: &str, value: &'a toml::Value) -> Result<&'a toml::Table, String> {
    value
        .as_table()
        .ok_or_else(|| format!("`{what}` must be a table"))
}

fn parse_appearance(table: &toml::Table, user: &mut UserConfig) -> Result<(), String> {
    for (key, value) in table {
        match key.as_str() {
            "follow-mandara" => {
                user.follow_mandara = value
                    .as_bool()
                    .ok_or("`appearance.follow-mandara` must be true or false")?;
            }
            "color-scheme" => user.color_scheme = color_scheme(value)?,
            "accent-color" => user.accent = accent(value)?,
            "contrast" => user.contrast = flag("contrast", value, "high", "normal")?,
            "reduced-motion" => {
                user.reduced_motion = flag("reduced-motion", value, "reduce", "no-preference")?;
            }
            other => log::warn!("config: ignoring unknown key `appearance.{other}`"),
        }
    }
    Ok(())
}

/// `None` is "auto": the desktop decides.
fn color_scheme(value: &toml::Value) -> Result<Option<u32>, String> {
    let bad = || "`appearance.color-scheme` must be \"auto\", \"default\", \"dark\", \"light\" or 0, 1, 2";
    match value {
        toml::Value::String(s) => match s.as_str() {
            "auto" => Ok(None),
            "default" | "none" | "no-preference" => Ok(Some(0)),
            "dark" | "prefer-dark" => Ok(Some(1)),
            "light" | "prefer-light" => Ok(Some(2)),
            _ => Err(bad().into()),
        },
        toml::Value::Integer(n @ 0..=2) => Ok(Some(*n as u32)),
        _ => Err(bad().into()),
    }
}

/// A 0/1 preference written as `true`/`false`, 0/1, `"auto"`, or one of the two words.
fn flag(key: &str, value: &toml::Value, on: &str, off: &str) -> Result<Option<u32>, String> {
    match value {
        toml::Value::String(s) if s == "auto" => Ok(None),
        toml::Value::String(s) if s == on => Ok(Some(1)),
        toml::Value::String(s) if s == off => Ok(Some(0)),
        toml::Value::Boolean(b) => Ok(Some(u32::from(*b))),
        toml::Value::Integer(n @ 0..=1) => Ok(Some(*n as u32)),
        _ => Err(format!(
            "`appearance.{key}` must be \"auto\", \"{on}\", \"{off}\", true, false, 0 or 1"
        )),
    }
}

/// `"#rrggbb"` or `[r, g, b]` with each channel in `[0, 1]`; `"auto"` leaves it to the desktop.
fn accent(value: &toml::Value) -> Result<Option<[f64; 3]>, String> {
    let bad = || "`appearance.accent-color` must be \"auto\", \"#rrggbb\" or [r, g, b] in 0..1";
    match value {
        toml::Value::String(s) if s == "auto" => Ok(None),
        toml::Value::String(s) => hex_color(s).map(Some).ok_or_else(|| bad().into()),
        toml::Value::Array(channels) => {
            let rgb: Vec<f64> = channels
                .iter()
                .map(|c| match c {
                    toml::Value::Float(f) => Some(*f),
                    toml::Value::Integer(n) => Some(*n as f64),
                    _ => None,
                })
                .collect::<Option<_>>()
                .ok_or_else(bad)?;
            match rgb[..] {
                [r, g, b] if rgb.iter().all(|c| (0.0..=1.0).contains(c)) => Ok(Some([r, g, b])),
                _ => Err(bad().into()),
            }
        }
        _ => Err(bad().into()),
    }
}

/// `#rrggbb` (the `#` is optional) as sRGB channels in `[0, 1]`.
fn hex_color(text: &str) -> Option<[f64; 3]> {
    let digits = text.strip_prefix('#').unwrap_or(text);
    if digits.len() != 6 || !digits.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let channel =
        |i: usize| u8::from_str_radix(&digits[i..i + 2], 16).map(|c| f64::from(c) / 255.0);
    Some([channel(0).ok()?, channel(2).ok()?, channel(4).ok()?])
}

fn parse_settings(table: &toml::Table, user: &mut UserConfig) -> Result<(), String> {
    for (namespace, keys) in table {
        if namespace == APPEARANCE {
            return Err(format!("set {APPEARANCE} in the [appearance] table"));
        }
        if !namespace.contains('.') {
            return Err(format!(
                "`settings.{namespace}` is not a namespace; quote dotted names, as in \
                 [settings.\"org.gnome.desktop.interface\"]"
            ));
        }
        let keys = as_table(&format!("settings.{namespace}"), keys)?;
        let entry = user.extra.entry(namespace.clone()).or_default();
        for (key, value) in keys {
            entry.insert(key.clone(), to_variant(value));
        }
    }
    Ok(())
}

fn parse_lockdown(table: &toml::Table, user: &mut UserConfig) -> Result<(), String> {
    for (key, value) in table {
        let Some(slot) = user.lockdown.slot(key) else {
            log::warn!("config: ignoring unknown key `lockdown.{key}`");
            continue;
        };
        *slot = value
            .as_bool()
            .ok_or_else(|| format!("`lockdown.{key}` must be true or false"))?;
    }
    Ok(())
}

/// Maps a TOML value to the D-Bus type a toolkit expects: strings `s`, integers `i` (`x` when
/// too large), floats `d`, booleans `b`, tables `a{sv}`, and arrays `a<T>` of their elements' type
/// (`as` when empty, `av` when the elements differ).
fn to_variant(value: &toml::Value) -> Variant<'static> {
    match value {
        toml::Value::String(s) => Variant::from(s.clone()),
        toml::Value::Integer(n) => match i32::try_from(*n) {
            Ok(n) => Variant::from(n),
            Err(_) => Variant::from(*n),
        },
        toml::Value::Float(f) => Variant::from(*f),
        toml::Value::Boolean(b) => Variant::from(*b),
        toml::Value::Datetime(d) => Variant::from(d.to_string()),
        toml::Value::Array(items) => {
            let items: Vec<Variant<'static>> = items.iter().map(to_variant).collect();
            let element = match items.first() {
                None => Signature::Str,
                Some(first)
                    if items
                        .iter()
                        .all(|i| i.value_signature() == first.value_signature()) =>
                {
                    first.value_signature().clone()
                }
                Some(_) => Signature::Variant,
            };
            let boxed = element == Signature::Variant;
            let mut array = Array::new(&element);
            for item in items {
                let item = if boxed && item.value_signature() != &Signature::Variant {
                    Variant::Variant(Box::new(item))
                } else {
                    item
                };
                if let Err(e) = array.append(item) {
                    log::warn!("config: cannot build array: {e}");
                }
            }
            Variant::Array(array)
        }
        toml::Value::Table(table) => {
            let mut dict = Dict::new(&Signature::Str, &Signature::Variant);
            for (key, value) in table {
                let entry = dict.append(
                    Variant::from(key.clone()),
                    Variant::Variant(Box::new(to_variant(value))),
                );
                if let Err(e) = entry {
                    log::warn!("config: cannot build table: {e}");
                }
            }
            Variant::Dict(dict)
        }
    }
}

// --- Mandara ---------------------------------------------------------------------------------

/// What the Mandara shell says about the appearance. `None` means it says nothing.
#[derive(Clone, Debug, Default, PartialEq)]
struct Mandara {
    /// 1 for `theme.mode = "dark"`, 2 for `"light"`.
    scheme: Option<u32>,
    high_contrast: Option<bool>,
    reduce_motion: Option<bool>,
    accent: Option<[f64; 3]>,
    /// `Palette` key -> `#rrggbb[aa]`, from `mandara-colors.css`.
    palette: BTreeMap<&'static str, String>,
    /// The quoted source named in the header comment of `mandara-colors.css`.
    palette_name: Option<String>,
    /// `[typography] scale`, 1.0 when unset; `None` without a readable `config.toml`.
    text_scale: Option<f64>,
    ui_font: Option<String>,
    mono_font: Option<String>,
    cursor_theme: Option<String>,
    cursor_size: Option<i32>,
}

/// The values of Mandara's `config.toml` that matter here.
#[derive(Clone, Debug, Default, PartialEq)]
struct MandaraConfig {
    scheme: Option<u32>,
    high_contrast: Option<bool>,
    reduce_motion: Option<bool>,
    text_scale: f64,
    ui_font: Option<String>,
    mono_font: Option<String>,
    cursor_theme: Option<String>,
    cursor_size: Option<i32>,
}

/// A non-empty string value of `table[key]`.
fn text_of(table: Option<&toml::Table>, key: &str) -> Option<String> {
    table?
        .get(key)?
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

/// The values of Mandara's `config.toml` that matter here, or `None` when the text does not
/// parse (it may be caught mid-write).
fn parse_mandara_config(text: &str) -> Option<MandaraConfig> {
    let table: toml::Table = text.parse().ok()?;
    let theme = table.get("theme").and_then(toml::Value::as_table);
    let scheme = match theme
        .and_then(|t| t.get("mode"))
        .and_then(toml::Value::as_str)
    {
        Some("dark") => Some(1),
        Some("light") => Some(2),
        _ => None,
    };
    let high_contrast = theme
        .and_then(|t| t.get("adjustments"))
        .and_then(|a| a.get("high_contrast"))
        .and_then(toml::Value::as_bool);
    let reduce_motion = table
        .get("motion")
        .and_then(|m| m.get("reduce_motion"))
        .and_then(toml::Value::as_bool);
    let typography = table.get("typography").and_then(toml::Value::as_table);
    let text_scale = typography
        .and_then(|t| t.get("scale"))
        .and_then(|v| v.as_float().or_else(|| v.as_integer().map(|i| i as f64)))
        .filter(|s| s.is_finite() && *s > 0.0)
        .unwrap_or(1.0);
    let cursor = table
        .get("compositor")
        .and_then(|c| c.get("input"))
        .and_then(|i| i.get("cursor"))
        .and_then(toml::Value::as_table);
    Some(MandaraConfig {
        scheme,
        high_contrast,
        reduce_motion,
        text_scale,
        ui_font: text_of(typography, "ui_font"),
        mono_font: text_of(typography, "mono_font"),
        cursor_theme: text_of(cursor, "theme"),
        cursor_size: cursor
            .and_then(|c| c.get("size"))
            .and_then(toml::Value::as_integer)
            .and_then(|n| i32::try_from(n).ok())
            .filter(|n| *n > 0),
    })
}

/// Every `@define-color name value;` of the text, in order.
fn define_colors(text: &str) -> impl Iterator<Item = (&str, &str)> {
    text.split("@define-color").skip(1).filter_map(|rest| {
        let (name, value) = rest
            .split(';')
            .next()?
            .trim()
            .split_once(char::is_whitespace)?;
        Some((name, value.trim()))
    })
}

/// `#rrggbb`, `#rrggbbaa` or `rgba(r, g, b, a)` (channels 0-255, alpha 0-1) as `#rrggbb[aa]`.
/// A fully opaque `rgba` loses its alpha.
fn css_color(value: &str) -> Option<String> {
    if let Some(hex) = value.strip_prefix('#') {
        return (matches!(hex.len(), 6 | 8) && hex.bytes().all(|b| b.is_ascii_hexdigit()))
            .then(|| format!("#{}", hex.to_ascii_lowercase()));
    }
    let inner = value
        .strip_prefix("rgba(")
        .or_else(|| value.strip_prefix("rgb("))?
        .strip_suffix(')')?;
    let parts: Vec<f64> = inner
        .split(',')
        .map(|p| p.trim().parse().ok())
        .collect::<Option<_>>()?;
    let byte = |v: f64| v.round().clamp(0.0, 255.0) as u8;
    match parts[..] {
        [r, g, b] => Some(format!("#{:02x}{:02x}{:02x}", byte(r), byte(g), byte(b))),
        [r, g, b, a] => {
            let (r, g, b, a) = (byte(r), byte(g), byte(b), byte(a.clamp(0.0, 1.0) * 255.0));
            Some(if a == 255 {
                format!("#{r:02x}{g:02x}{b:02x}")
            } else {
                format!("#{r:02x}{g:02x}{b:02x}{a:02x}")
            })
        }
        _ => None,
    }
}

/// The `Palette` entries of `mandara-colors.css`.
fn palette_from_css(text: &str) -> BTreeMap<&'static str, String> {
    let colors: BTreeMap<&str, &str> = define_colors(text).collect();
    PALETTE_KEYS
        .iter()
        .filter_map(|(key, source)| Some((*key, css_color(colors.get(source)?)?)))
        .collect()
}

/// The first quoted string of the header comment, e.g. `wallhaven-k81776 · Tonal Spot`.
fn palette_name(text: &str) -> Option<String> {
    let comment = text.trim_start().strip_prefix("/*")?.split("*/").next()?;
    let name = comment.split('"').nth(1)?.trim();
    (!name.is_empty()).then(|| name.to_owned())
}

/// The accent from the GTK colours Mandara generates: `@define-color accent_color #rrggbb;`.
fn accent_from_css(text: &str) -> Option<[f64; 3]> {
    let rest = text.split("@define-color accent_color").nth(1)?;
    hex_color(rest.split(';').next()?.trim())
}

/// The accent from the compositor include Mandara generates: `active-gradient from="#rrggbb"`.
fn accent_from_kdl(text: &str) -> Option<[f64; 3]> {
    let rest = text.split("active-gradient").nth(1)?;
    let rest = rest.split("from=\"").nth(1)?;
    hex_color(rest.split('"').next()?)
}

/// Where every source lives, derived from `$XDG_CONFIG_HOME`.
struct Paths {
    home: PathBuf,
    user: PathBuf,
    mandara_config: PathBuf,
    mandara_css: PathBuf,
    mandara_kdl: PathBuf,
}

impl Paths {
    fn new() -> Self {
        let home = std::env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
            .or_else(|| std::env::var_os("HOME").map(|h| Path::new(&h).join(".config")))
            .unwrap_or_else(|| PathBuf::from("/nonexistent"));
        Self {
            user: home.join("xdg-desktop-portal-gpui/config.toml"),
            mandara_config: home.join("mandara/config.toml"),
            mandara_css: home.join("gtk-4.0/mandara-colors.css"),
            mandara_kdl: home.join("mandara/generated/niri.kdl"),
            home,
        }
    }

    fn files(&self) -> [&Path; 4] {
        [
            &self.user,
            &self.mandara_config,
            &self.mandara_css,
            &self.mandara_kdl,
        ]
    }

    /// Every directory that must be watched, parents first; the config home is there to notice
    /// the others being created.
    fn dirs(&self) -> Vec<&Path> {
        let mut dirs = vec![self.home.as_path()];
        for file in self.files() {
            if let Some(dir) = file.parent()
                && !dirs.contains(&dir)
            {
                dirs.push(dir);
            }
        }
        dirs
    }

    /// Reads Mandara's state; a source that exists but cannot be parsed keeps its `previous`
    /// values.
    fn load_mandara(&self, previous: &Mandara) -> Mandara {
        let mut mandara = previous.clone();
        match read(&self.mandara_config) {
            Ok(None) => {
                mandara.scheme = None;
                mandara.high_contrast = None;
                mandara.reduce_motion = None;
                mandara.text_scale = None;
                mandara.ui_font = None;
                mandara.mono_font = None;
                mandara.cursor_theme = None;
                mandara.cursor_size = None;
            }
            Ok(Some(text)) => {
                if let Some(config) = parse_mandara_config(&text) {
                    mandara.scheme = config.scheme;
                    mandara.high_contrast = config.high_contrast;
                    mandara.reduce_motion = config.reduce_motion;
                    mandara.text_scale = Some(config.text_scale);
                    mandara.ui_font = config.ui_font;
                    mandara.mono_font = config.mono_font;
                    mandara.cursor_theme = config.cursor_theme;
                    mandara.cursor_size = config.cursor_size;
                }
            }
            Err(_) => {}
        }
        mandara.cursor_theme = mandara
            .cursor_theme
            .take()
            .or_else(|| env_text("XCURSOR_THEME"));
        mandara.cursor_size = mandara
            .cursor_size
            .take()
            .or_else(|| env_text("XCURSOR_SIZE")?.parse().ok().filter(|n| *n > 0));
        let css = read(&self.mandara_css).ok().flatten();
        let kdl = read(&self.mandara_kdl).ok().flatten();
        match css.as_deref() {
            Some(css) => {
                mandara.palette = palette_from_css(css);
                mandara.palette_name = palette_name(css);
            }
            None => {
                mandara.palette.clear();
                mandara.palette_name = None;
            }
        }
        mandara.accent = css
            .as_deref()
            .and_then(accent_from_css)
            .or_else(|| kdl.as_deref().and_then(accent_from_kdl));
        mandara
    }
}

/// A non-empty environment variable of the portal process.
fn env_text(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.is_empty())
}

/// The `org.gnome.desktop.interface` keys derived from Mandara.
fn interface_of(mandara: &Mandara) -> BTreeMap<String, Variant<'static>> {
    let mut keys = BTreeMap::new();
    let mut put = |key: &str, value: Variant<'static>| keys.insert(key.to_owned(), value);
    if let Some(scale) = mandara.text_scale {
        put("text-scaling-factor", Variant::from(scale));
    }
    if let Some(font) = &mandara.ui_font {
        put("font-name", Variant::from(format!("{font} {FONT_SIZE}")));
    }
    if let Some(font) = &mandara.mono_font {
        put(
            "monospace-font-name",
            Variant::from(format!("{font} {FONT_SIZE}")),
        );
    }
    if let Some(theme) = &mandara.cursor_theme {
        put("cursor-theme", Variant::from(theme.clone()));
    }
    if let Some(size) = mandara.cursor_size {
        put("cursor-size", Variant::from(size));
    }
    keys
}

/// The file's text, or `None` when it does not exist.
fn read(path: &Path) -> io::Result<Option<String>> {
    match fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => {
            log::warn!("cannot read {}: {e}", path.display());
            Err(e)
        }
    }
}

/// Combines the user's file with Mandara's state. A value the user sets wins; the rest follows
/// Mandara (unless told not to) and otherwise means "no preference". An unset accent is
/// published as `(-1, -1, -1)`, which the specification defines as "no accent".
fn compose(user: &UserConfig, mandara: &Mandara) -> Snapshot {
    let flag_of = |value: Option<bool>| value.map(u32::from);
    let (scheme, accent, contrast, motion) = if user.follow_mandara {
        (
            mandara.scheme,
            mandara.accent,
            flag_of(mandara.high_contrast),
            flag_of(mandara.reduce_motion),
        )
    } else {
        (None, None, None, None)
    };
    let [r, g, b] = user.accent.or(accent).unwrap_or([-1.0; 3]);

    // Derived namespaces first; the user's `[settings]` win per key.
    let mut settings = Namespaces::new();
    if user.follow_mandara {
        let interface = interface_of(mandara);
        if !interface.is_empty() {
            settings.insert(INTERFACE.to_owned(), interface);
        }
        if !mandara.palette.is_empty() {
            let mut palette: BTreeMap<String, Variant<'static>> = mandara
                .palette
                .iter()
                .map(|(key, value)| ((*key).to_owned(), Variant::from(value.clone())))
                .collect();
            if let Some(name) = &mandara.palette_name {
                palette.insert("name".to_owned(), Variant::from(name.clone()));
            }
            settings.insert(PALETTE.to_owned(), palette);
        }
    }
    for (namespace, keys) in &user.extra {
        settings
            .entry(namespace.clone())
            .or_default()
            .extend(keys.iter().map(|(k, v)| (k.clone(), v.clone())));
    }
    settings.insert(
        APPEARANCE.to_owned(),
        BTreeMap::from([
            (
                "color-scheme".to_owned(),
                Variant::from(user.color_scheme.or(scheme).unwrap_or(0)),
            ),
            ("accent-color".to_owned(), Variant::from((r, g, b))),
            (
                "contrast".to_owned(),
                Variant::from(user.contrast.or(contrast).unwrap_or(0)),
            ),
            (
                "reduced-motion".to_owned(),
                Variant::from(user.reduced_motion.or(motion).unwrap_or(0)),
            ),
        ]),
    );
    Snapshot {
        settings,
        lockdown: user.lockdown,
    }
}

// --- the hub ---------------------------------------------------------------------------------

struct State {
    snapshot: Arc<Snapshot>,
    /// The text `user` was parsed from, so a broken file warns once, not on every reload.
    user_text: Option<String>,
    user: UserConfig,
    mandara: Mandara,
    subscribers: Vec<mpsc::UnboundedSender<()>>,
}

struct Hub {
    paths: Paths,
    state: Mutex<State>,
    attach: Mutex<Attach>,
}

impl Hub {
    fn state(&self) -> MutexGuard<'_, State> {
        lock(&self.state)
    }

    /// Re-reads every source and wakes the followers when the result differs.
    fn reload(&self) {
        let text = read(&self.paths.user);
        let mut state = self.state();
        if let Ok(text) = text
            && text != state.user_text
        {
            match text.as_deref().map(parse_user).transpose() {
                Ok(user) => {
                    state.user = user.unwrap_or_default();
                    log::info!("loaded {}", self.paths.user.display());
                }
                Err(e) => log::warn!(
                    "{}: {e}; keeping the previous configuration",
                    self.paths.user.display()
                ),
            }
            state.user_text = text;
        }
        state.mandara = self.paths.load_mandara(&state.mandara);
        let snapshot = compose(&state.user, &state.mandara);
        if snapshot == *state.snapshot {
            return;
        }
        state.snapshot = Arc::new(snapshot);
        state.subscribers.retain(|tx| tx.unbounded_send(()).is_ok());
    }
}

static HUB: LazyLock<Hub> = LazyLock::new(|| {
    let hub = Hub {
        paths: Paths::new(),
        state: Mutex::new(State {
            snapshot: Arc::default(),
            user_text: None,
            user: UserConfig::default(),
            mandara: Mandara::default(),
            subscribers: Vec::new(),
        }),
        attach: Mutex::new(Attach::default()),
    };
    hub.reload();
    if let Err(e) = std::thread::Builder::new()
        .name("config-watch".into())
        .spawn(|| watch(&HUB))
    {
        log::warn!("cannot watch the configuration: {e}");
    }
    hub
});

fn hub() -> &'static Hub {
    &HUB
}

/// Whether `event` may change what a reload reads: something was created, written, renamed or
/// removed at one of the sources or at one of their directories. Reads (the `Access` events our
/// own reload causes) never count.
fn relevant(event: &notify::Event, paths: &Paths) -> bool {
    let dirs = paths.dirs();
    !matches!(event.kind, EventKind::Access(_))
        && event
            .paths
            .iter()
            .any(|p| paths.files().contains(&p.as_path()) || dirs.contains(&p.as_path()))
}

/// Watches the directories holding the sources (editors replace files instead of writing them,
/// so the files themselves cannot be watched) and reloads when they change. Each round watches
/// the directories again: one that was deleted and created anew loses its watch, and one that
/// did not exist yet is picked up when its parent reports it.
fn watch(hub: &'static Hub) {
    let (tx, rx) = std::sync::mpsc::channel();
    let watcher =
        notify::recommended_watcher(move |event: notify::Result<notify::Event>| match event {
            Ok(event) if relevant(&event, &hub.paths) => {
                let _ = tx.send(());
            }
            Ok(_) => {}
            Err(e) => log::warn!("watching the configuration: {e}"),
        });
    let mut watcher = match watcher {
        Ok(watcher) => watcher,
        Err(e) => return log::warn!("cannot watch the configuration: {e}"),
    };

    loop {
        for dir in hub.paths.dirs() {
            let _ = watcher.unwatch(dir);
            if let Err(e) = watcher.watch(dir, RecursiveMode::NonRecursive) {
                log::debug!("not watching {}: {e}", dir.display());
            }
        }
        hub.reload();
        if rx.recv().is_err() {
            return;
        }
        while rx.recv_timeout(DEBOUNCE).is_ok() {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn variant(text: &str) -> Variant<'static> {
        let table: toml::Table = format!("v = {text}").parse().expect("valid toml");
        to_variant(&table["v"])
    }

    fn signature(text: &str) -> String {
        variant(text).value_signature().to_string()
    }

    #[test]
    fn scalars_map_to_their_dbus_types() {
        assert_eq!(variant("\"Adwaita\""), Variant::from("Adwaita".to_owned()));
        assert_eq!(variant("24"), Variant::from(24i32));
        assert_eq!(variant("1.25"), Variant::from(1.25f64));
        assert_eq!(variant("true"), Variant::from(true));
        assert_eq!(signature("5000000000"), "x");
    }

    #[test]
    fn arrays_take_the_type_of_their_elements() {
        assert_eq!(signature("[\"a\", \"b\"]"), "as");
        assert_eq!(signature("[1, 2]"), "ai");
        assert_eq!(signature("[]"), "as");
        assert_eq!(signature("[[1], [2]]"), "aai");
        assert_eq!(signature("[1, \"a\", 2.0]"), "av");
        let mixed = variant("[1, \"a\"]");
        let Variant::Array(array) = &mixed else {
            panic!("not an array: {mixed:?}")
        };
        assert_eq!(array.len(), 2);
    }

    #[test]
    fn tables_become_string_variant_dicts() {
        assert_eq!(signature("{ a = 1, b = \"x\" }"), "a{sv}");
    }

    #[test]
    fn parses_a_full_user_file() {
        let user = parse_user(
            r##"
            [appearance]
            color-scheme = "light"
            accent-color = "#3584e4"
            contrast = "high"
            reduced-motion = true

            [settings."org.gnome.desktop.interface"]
            gtk-theme = "adw-gtk3"
            cursor-size = 24

            [lockdown]
            disable-printing = true
            "##,
        )
        .expect("valid config");
        assert_eq!(user.color_scheme, Some(2));
        assert_eq!(user.contrast, Some(1));
        assert_eq!(user.reduced_motion, Some(1));
        let [r, g, b] = user.accent.expect("accent");
        assert!(
            (r - 53.0 / 255.0).abs() < 1e-9
                && (g - 132.0 / 255.0).abs() < 1e-9
                && (b - 228.0 / 255.0).abs() < 1e-9
        );
        assert_eq!(
            user.extra["org.gnome.desktop.interface"]["cursor-size"],
            Variant::from(24i32)
        );
        assert!(user.lockdown.disable_printing && !user.lockdown.disable_camera);
        assert!(user.follow_mandara);
    }

    #[test]
    fn rejects_values_that_would_misconfigure_the_desktop() {
        for bad in [
            "[appearance]\ncolor-scheme = \"purple\"",
            "[appearance]\ncolor-scheme = 3",
            "[appearance]\naccent-color = [0.2, 0.4]",
            "[appearance]\naccent-color = [0.2, 0.4, 2.0]",
            "[appearance]\naccent-color = \"blue\"",
            "[appearance]\nreduced-motion = 2",
            "[lockdown]\ndisable-camera = \"yes\"",
            "[settings.org.gnome.desktop.interface]\ngtk-theme = \"x\"",
            "[settings.\"org.freedesktop.appearance\"]\ncolor-scheme = 1",
            "[appearance\n",
        ] {
            assert!(parse_user(bad).is_err(), "accepted: {bad}");
        }
    }

    #[test]
    fn user_values_win_and_mandara_fills_the_rest() {
        let mandara = Mandara {
            scheme: Some(1),
            high_contrast: Some(true),
            reduce_motion: Some(false),
            accent: Some([1.0, 0.0, 0.0]),
            ..Mandara::default()
        };
        let appearance = |s: &Snapshot, key: &str| s.settings[APPEARANCE][key].clone();

        let auto = compose(&parse_user("").unwrap(), &mandara);
        assert_eq!(appearance(&auto, "color-scheme"), Variant::from(1u32));
        assert_eq!(appearance(&auto, "contrast"), Variant::from(1u32));
        assert_eq!(appearance(&auto, "reduced-motion"), Variant::from(0u32));
        assert_eq!(
            appearance(&auto, "accent-color"),
            Variant::from((1.0f64, 0.0f64, 0.0f64))
        );

        let set = compose(
            &parse_user("[appearance]\ncolor-scheme = \"light\"\naccent-color = [0, 1, 0]")
                .unwrap(),
            &mandara,
        );
        assert_eq!(appearance(&set, "color-scheme"), Variant::from(2u32));
        assert_eq!(
            appearance(&set, "accent-color"),
            Variant::from((0.0f64, 1.0f64, 0.0f64))
        );
        assert_eq!(appearance(&set, "contrast"), Variant::from(1u32));
    }

    #[test]
    fn a_missing_file_follows_mandara() {
        let mandara = Mandara {
            scheme: Some(2),
            ..Mandara::default()
        };
        let snapshot = compose(&UserConfig::default(), &mandara);
        assert_eq!(
            snapshot.settings[APPEARANCE]["color-scheme"],
            Variant::from(2u32)
        );
        assert_eq!(snapshot.lockdown, Lockdown::default());
    }

    #[test]
    fn without_mandara_nothing_is_preferred() {
        let user = parse_user("[appearance]\nfollow-mandara = false").unwrap();
        let mandara = Mandara {
            scheme: Some(1),
            ..Mandara::default()
        };
        let snapshot = compose(&user, &mandara);
        assert_eq!(
            snapshot.settings[APPEARANCE]["color-scheme"],
            Variant::from(0u32)
        );
        assert_eq!(
            snapshot.settings[APPEARANCE]["accent-color"],
            Variant::from((-1.0f64, -1.0f64, -1.0f64))
        );
    }

    #[test]
    fn reads_mandara_state() {
        let config = "[theme]\nmode = \"light\"\n[theme.adjustments]\nhigh_contrast = true\n[motion]\nreduce_motion = true\n";
        let parsed = parse_mandara_config(config).unwrap();
        assert_eq!(
            (parsed.scheme, parsed.high_contrast, parsed.reduce_motion),
            (Some(2), Some(true), Some(true))
        );
        let auto = parse_mandara_config("[theme]\nmode = \"auto\"\n").unwrap();
        assert_eq!(
            (auto.scheme, auto.high_contrast, auto.reduce_motion),
            (None, None, None)
        );
        assert_eq!(parse_mandara_config("[theme\n"), None);
        let motion = parse_mandara_config("[motion]\nreduce_motion = true\n").unwrap();
        assert_eq!(motion.reduce_motion, Some(true));

        let css = "@define-color accent_bg_color #111111;\n@define-color accent_color #d8bafb;\n";
        assert_eq!(accent_from_css(css), hex_color("#d8bafb"));
        let kdl = "focus-ring {\n  active-gradient from=\"#d8bafb\" to=\"#fcb3f4\" angle=45\n}";
        assert_eq!(accent_from_kdl(kdl), hex_color("d8bafb"));
        assert_eq!(hex_color("#fff"), None);
    }

    const CSS: &str = "/* Generated by Mandara from \"wallhaven-k81776 · Tonal Spot\" */
@define-color window_bg_color #111318;
@define-color window_fg_color #E2E2E9;
@define-color sidebar_bg_color rgba(30, 32, 38, 0.5);
@define-color card_bg_color #1E2026;
@define-color accent_bg_color #D8BAFB;
@define-color accent_color #d8bafb;
@define-color borders rgba(255, 255, 255, 1);
@define-color unrelated #123456;
";

    #[test]
    fn parses_the_palette_and_converts_rgba() {
        let palette = palette_from_css(CSS);
        assert_eq!(palette["bg"], "#111318");
        assert_eq!(palette["fg"], "#e2e2e9");
        assert_eq!(palette["panel"], "#1e202680");
        assert_eq!(palette["border"], "#ffffff");
        assert_eq!(palette["accent"], "#d8bafb");
        assert!(!palette.contains_key("error"));
        assert_eq!(
            palette_name(CSS).as_deref(),
            Some("wallhaven-k81776 · Tonal Spot")
        );
        assert_eq!(css_color("rgba(1, 2, 3, 0)").as_deref(), Some("#01020300"));
        assert_eq!(css_color("rgb(1, 2, 3)").as_deref(), Some("#010203"));
        assert_eq!(css_color("red"), None);
        assert_eq!(css_color("#12345"), None);
    }

    fn themed() -> Mandara {
        let config = parse_mandara_config(
            "[typography]\nscale = 1.25\nui_font = \"Inter\"\nmono_font = \"\"\n\
             [compositor.input.cursor]\ntheme = \"Bibata\"\nsize = 32\n",
        )
        .unwrap();
        Mandara {
            palette: palette_from_css(CSS),
            palette_name: palette_name(CSS),
            text_scale: Some(config.text_scale),
            ui_font: config.ui_font,
            mono_font: config.mono_font,
            cursor_theme: config.cursor_theme,
            cursor_size: config.cursor_size,
            ..Mandara::default()
        }
    }

    #[test]
    fn publishes_the_palette_and_derived_interface_keys() {
        let snapshot = compose(&UserConfig::default(), &themed());
        let interface = &snapshot.settings[INTERFACE];
        assert_eq!(interface["text-scaling-factor"], Variant::from(1.25f64));
        assert_eq!(interface["font-name"], Variant::from("Inter 11".to_owned()));
        assert!(!interface.contains_key("monospace-font-name"));
        assert_eq!(
            interface["cursor-theme"],
            Variant::from("Bibata".to_owned())
        );
        assert_eq!(interface["cursor-size"], Variant::from(32i32));
        let palette = &snapshot.settings[PALETTE];
        assert_eq!(palette["bg"], Variant::from("#111318".to_owned()));
        assert_eq!(
            palette["name"],
            Variant::from("wallhaven-k81776 · Tonal Spot".to_owned())
        );
    }

    #[test]
    fn user_settings_override_derived_keys_one_by_one() {
        let user = parse_user(
            "[settings.\"io.github.m0rf30.Palette\"]\nbg = \"#000000\"\n\
             [settings.\"org.gnome.desktop.interface\"]\nfont-name = \"Cantarell 10\"\n",
        )
        .unwrap();
        let snapshot = compose(&user, &themed());
        assert_eq!(
            snapshot.settings[PALETTE]["bg"],
            Variant::from("#000000".to_owned())
        );
        assert_eq!(
            snapshot.settings[PALETTE]["fg"],
            Variant::from("#e2e2e9".to_owned())
        );
        let interface = &snapshot.settings[INTERFACE];
        assert_eq!(
            interface["font-name"],
            Variant::from("Cantarell 10".to_owned())
        );
        assert_eq!(interface["cursor-size"], Variant::from(32i32));
    }

    #[test]
    fn not_following_mandara_publishes_no_palette_or_derived_keys() {
        let user = parse_user(
            "[appearance]\nfollow-mandara = false\n\
             [settings.\"org.gnome.desktop.interface\"]\ncursor-size = 48\n",
        )
        .unwrap();
        let snapshot = compose(&user, &themed());
        assert!(!snapshot.settings.contains_key(PALETTE));
        let interface = &snapshot.settings[INTERFACE];
        assert_eq!(interface.len(), 1);
        assert_eq!(interface["cursor-size"], Variant::from(48i32));
    }
}
