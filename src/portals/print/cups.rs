//! CUPS through its command-line tools: which printers exist, what each one can do, and
//! handing a document to `lp`.
//!
//! `LC_ALL=C` keeps the tools' output in the English form the parsers expect. The one
//! exception is `lpoptions -l`, whose layout does not depend on the locale: it is run in the
//! user's own, so the printer's option names come back translated.
//!
//! A printer's capabilities come from `lpoptions -p <printer> -l`, which lists PPD options
//! and IPP attributes alike as `Name/Label: a *b c`. The paper sizes, two-sided and colour
//! modes get their own handling; the options a user commonly changes (quality, resolution,
//! media type, tray, output bin) are kept as [`Choice`]s so the dialog can offer exactly the
//! values the printer advertises. Only values that pass [`is_token`] are kept, since `lp -o`
//! splits its option string on whitespace and treats `=`, quotes and backslashes specially.
//! The hardware margins of each paper size come from the PPD the CUPS daemon serves for the
//! queue, when it has one.

use std::{
    collections::HashMap,
    io::{self, BufRead, BufReader, Write},
    os::{fd::OwnedFd, unix::net::UnixStream},
    path::PathBuf,
    process::{Command, Output, Stdio},
    time::{Duration, Instant},
};

use super::job::Margins;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum State {
    #[default]
    Idle,
    Printing,
    Paused,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Printer {
    pub name: String,
    pub description: Option<String>,
    pub location: Option<String>,
    pub state: State,
    pub is_default: bool,
}

/// Why no printers could be listed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Problem {
    /// The CUPS command-line tools are not installed.
    NotInstalled,
    /// The tools ran but the print service did not answer.
    Unreachable,
}

#[derive(Clone, Debug, Default)]
pub struct Listing {
    pub printers: Vec<Printer>,
    pub problem: Option<Problem>,
}

fn run(program: &str, args: &[&str]) -> io::Result<Output> {
    let mut command = Command::new(program);
    command.args(args).env("LC_ALL", "C").stdin(Stdio::null());
    output_within(command, TOOL_TIMEOUT)
}

/// Like [`run`], in the user's locale.
fn run_localised(program: &str, args: &[&str]) -> io::Result<Output> {
    let mut command = Command::new(program);
    command.args(args).stdin(Stdio::null());
    output_within(command, TOOL_TIMEOUT)
}

/// How long a CUPS query may take: a hung scheduler or a dead network printer must not keep
/// the dialog from appearing.
const TOOL_TIMEOUT: Duration = Duration::from_secs(15);

/// `command.output()`, killing the child when it outlives `limit`.
fn output_within(mut command: Command, limit: Duration) -> io::Result<Output> {
    let mut child = command
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    fn drain<R: io::Read + Send + 'static>(pipe: Option<R>) -> std::thread::JoinHandle<Vec<u8>> {
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            if let Some(mut p) = pipe {
                let _ = p.read_to_end(&mut buf);
            }
            buf
        })
    }
    let stdout = drain(child.stdout.take());
    let stderr = drain(child.stderr.take());
    let deadline = Instant::now() + limit;
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return Err(io::Error::new(io::ErrorKind::TimedOut, "timed out"));
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    Ok(Output {
        status,
        stdout: stdout.join().unwrap_or_default(),
        stderr: stderr.join().unwrap_or_default(),
    })
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

/// The configured destinations, the default one first. Blocking.
pub fn list() -> Listing {
    let destinations = match run("lpstat", &["-e"]) {
        Ok(out) if out.status.success() => parse_destinations(&stdout(&out)),
        Ok(out) => {
            log::warn!(
                "lpstat -e failed: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            );
            return Listing {
                printers: Vec::new(),
                problem: Some(Problem::Unreachable),
            };
        }
        Err(e) => {
            log::info!("cannot run lpstat: {e}");
            return Listing {
                printers: Vec::new(),
                problem: Some(Problem::NotInstalled),
            };
        }
    };
    let default = run("lpstat", &["-d"])
        .ok()
        .and_then(|out| parse_default(&stdout(&out)));
    let mut details = run("lpstat", &["-l", "-p"])
        .map(|out| parse_details(&stdout(&out)))
        .unwrap_or_default();
    let mut printers: Vec<Printer> = destinations
        .into_iter()
        .map(|name| {
            let d = details.remove(&name).unwrap_or_default();
            Printer {
                is_default: default.as_deref() == Some(name.as_str()),
                name,
                description: d.description,
                location: d.location,
                state: d.state,
            }
        })
        .collect();
    printers.sort_by_key(|p| !p.is_default);
    Listing {
        printers,
        problem: None,
    }
}

/// What `lpstat -l -p` says about one printer.
#[derive(Debug, Default, PartialEq)]
struct Details {
    description: Option<String>,
    location: Option<String>,
    state: State,
}

fn parse_destinations(output: &str) -> Vec<String> {
    output
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(str::to_string)
        .collect()
}

fn parse_default(output: &str) -> Option<String> {
    output
        .lines()
        .find_map(|l| l.strip_prefix("system default destination:"))
        .map(|name| name.trim().to_string())
        .filter(|name| !name.is_empty())
}

fn parse_details(output: &str) -> HashMap<String, Details> {
    let mut details = HashMap::new();
    let mut current: Option<String> = None;
    for line in output.lines() {
        if let Some(rest) = line.strip_prefix("printer ") {
            let (name, status) = rest.split_once(' ').unwrap_or((rest, ""));
            let state = if status.contains("disabled") {
                State::Paused
            } else if status.starts_with("now printing") {
                State::Printing
            } else {
                State::Idle
            };
            details.insert(
                name.to_string(),
                Details {
                    state,
                    ..Details::default()
                },
            );
            current = Some(name.to_string());
        } else if line.starts_with(char::is_whitespace)
            && let Some(d) = current.as_ref().and_then(|n| details.get_mut(n))
        {
            let line = line.trim();
            let value = |prefix: &str| {
                line.strip_prefix(prefix)
                    .map(|v| v.trim().to_string())
                    .filter(|v| !v.is_empty())
            };
            if let Some(v) = value("Description:") {
                d.description = Some(v);
            } else if let Some(v) = value("Location:") {
                d.location = Some(v);
            }
        } else {
            current = None;
        }
    }
    details
}

// Paper

/// A paper size a printer (or a file) can be set up for.
#[derive(Clone, Debug, PartialEq)]
pub struct Media {
    /// What `lp -o media=` takes: the PPD page size or the PWG name.
    pub value: String,
    pub label: String,
    /// PWG 5101.1 name, as the print settings carry it.
    pub pwg: String,
    /// Width and height in millimetres, portrait (width first, the shorter side).
    pub size: Option<(f64, f64)>,
    /// What the printer cannot reach at the paper's edges, portrait, when its PPD says.
    pub margins: Option<Margins>,
}

/// `(PPD names, PWG name, label, width mm, height mm)`.
type Standard = (
    &'static [&'static str],
    &'static str,
    &'static str,
    f64,
    f64,
);

const STANDARD: &[Standard] = &[
    (&["A4"], "iso_a4_210x297mm", "A4", 210.0, 297.0),
    (
        &["Letter", "na-letter"],
        "na_letter_8.5x11in",
        "Letter",
        215.9,
        279.4,
    ),
    (
        &["Legal", "na-legal"],
        "na_legal_8.5x14in",
        "Legal",
        215.9,
        355.6,
    ),
    (&["A3"], "iso_a3_297x420mm", "A3", 297.0, 420.0),
    (&["A5"], "iso_a5_148x210mm", "A5", 148.0, 210.0),
    (&["A6"], "iso_a6_105x148mm", "A6", 105.0, 148.0),
    (&["ISOB5"], "iso_b5_176x250mm", "B5", 176.0, 250.0),
    // Plain `B5` is the Japanese size in PPD naming.
    (&["B5"], "jis_b5_182x257mm", "B5 (JIS)", 182.0, 257.0),
    (
        &["Executive"],
        "na_executive_7.25x10.5in",
        "Executive",
        184.15,
        266.7,
    ),
    (
        &["Tabloid", "Ledger", "11x17", "w792h1224"],
        "na_ledger_11x17in",
        "Tabloid",
        279.4,
        431.8,
    ),
];

fn normalised(w: f64, h: f64) -> (f64, f64) {
    (w.min(h), w.max(h))
}

/// A size written `WxH` with an optional `in` or `mm` suffix (inches without one), or the
/// PPD points form `w288h432`.
fn parse_dimensions(text: &str) -> Option<(f64, f64)> {
    if let Some(rest) = text.strip_prefix('w')
        && let Some((w, h)) = rest.split_once('h')
    {
        let (w, h): (f64, f64) = (w.parse().ok()?, h.parse().ok()?);
        return Some(normalised(w * 25.4 / 72.0, h * 25.4 / 72.0));
    }
    let (body, scale) = if let Some(b) = text.strip_suffix("mm") {
        (b, 1.0)
    } else if let Some(b) = text.strip_suffix("in") {
        (b, 25.4)
    } else {
        (text, 25.4)
    };
    let (w, h) = body.split_once('x')?;
    let (w, h): (f64, f64) = (w.parse().ok()?, h.parse().ok()?);
    (w > 0.0 && h > 0.0).then(|| normalised(w * scale, h * scale))
}

/// `iso_a4_210x297mm` → its short name and size.
fn parse_pwg(name: &str) -> Option<(String, (f64, f64))> {
    let mut parts: Vec<&str> = name.split('_').collect();
    if parts.len() < 3 {
        return None;
    }
    let size = parse_dimensions(parts.pop()?)?;
    parts.remove(0);
    Some((parts.join(" "), size))
}

fn capitalised(text: &str) -> String {
    if text.len() <= 3 {
        return text.to_uppercase();
    }
    let text = text.replace('-', " ");
    let mut chars = text.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().chain(chars).collect(),
        None => String::new(),
    }
}

impl Media {
    /// The paper size a PPD `PageSize` or an IPP `media` value stands for.
    pub fn from_value(value: &str) -> Self {
        let (base, variant) = match value.split_once('.') {
            // "A4.Borderless", but not "iso_a4_8.27x11.69in".
            Some((b, v)) if !v.starts_with(|c: char| c.is_ascii_digit()) => (b, Some(v)),
            _ => (value, None),
        };
        let with_variant = |label: String| match variant {
            Some(v) => format!("{label} ({})", v.to_lowercase()),
            None => label,
        };
        if let Some((name, size)) = parse_pwg(value) {
            let label = STANDARD
                .iter()
                .find(|s| value.eq_ignore_ascii_case(s.1))
                .map(|s| s.2.to_string())
                .unwrap_or_else(|| capitalised(&name));
            return Self {
                value: value.into(),
                label,
                pwg: value.into(),
                size: Some(size),
                margins: None,
            };
        }
        if let Some(s) = STANDARD
            .iter()
            .find(|s| s.0.iter().any(|n| n.eq_ignore_ascii_case(base)))
        {
            return Self {
                value: value.into(),
                label: with_variant(s.2.to_string()),
                pwg: s.1.into(),
                size: Some(normalised(s.3, s.4)),
                margins: None,
            };
        }
        match parse_dimensions(base) {
            Some((w, h)) => Self {
                value: value.into(),
                label: with_variant(base.to_string()),
                pwg: format!("custom_{base}_{w:.0}x{h:.0}mm"),
                size: Some((w, h)),
                margins: None,
            },
            None => Self {
                value: value.into(),
                label: with_variant(base.to_string()),
                pwg: value.into(),
                size: None,
                margins: None,
            },
        }
    }
}

// Capabilities

/// Two-sided printing, in GTK's terms: `Horizontal` binds on the long edge.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Duplex {
    #[default]
    Simplex,
    Horizontal,
    Vertical,
}

impl Duplex {
    /// The `duplex` print setting.
    pub fn setting(self) -> &'static str {
        match self {
            Self::Simplex => "simplex",
            Self::Horizontal => "horizontal",
            Self::Vertical => "vertical",
        }
    }

    pub fn from_setting(text: &str) -> Option<Self> {
        match text {
            "simplex" => Some(Self::Simplex),
            "horizontal" => Some(Self::Horizontal),
            "vertical" => Some(Self::Vertical),
            _ => None,
        }
    }

    /// The IPP `sides` value, which CUPS maps onto the PPD's own duplex option.
    pub fn sides(self) -> &'static str {
        match self {
            Self::Simplex => "one-sided",
            Self::Horizontal => "two-sided-long-edge",
            Self::Vertical => "two-sided-short-edge",
        }
    }

    fn classify(value: &str) -> Option<Self> {
        let v = value.to_lowercase();
        if v == "none" || v == "one-sided" || v == "off" {
            Some(Self::Simplex)
        } else if v.contains("notumble") || v.contains("long-edge") {
            Some(Self::Horizontal)
        } else if v.contains("tumble") || v.contains("short-edge") {
            Some(Self::Vertical)
        } else {
            None
        }
    }
}

/// How a printer switches between colour and monochrome.
#[derive(Clone, Debug, PartialEq)]
pub struct ColorCaps {
    /// The option to set, `ColorModel` or `print-color-mode`.
    pub option: String,
    pub color: Option<String>,
    pub mono: Option<String>,
    pub default_color: bool,
}

/// What an option of the printer is for. It orders the rows in the dialog and picks the GTK
/// print setting that mirrors the choice.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Role {
    Quality,
    Resolution,
    MediaType,
    Tray,
    OutputBin,
}

impl Role {
    fn of(option: &str) -> Option<Self> {
        match option.to_lowercase().as_str() {
            "cupsprintquality" | "print-quality" | "outputmode" | "quality" => Some(Self::Quality),
            "resolution" | "printer-resolution" => Some(Self::Resolution),
            "mediatype" | "media-type" => Some(Self::MediaType),
            "inputslot" | "media-source" => Some(Self::Tray),
            "outputbin" | "output-bin" => Some(Self::OutputBin),
            _ => None,
        }
    }

    /// The GTK print setting that carries the choice next to `cups-<option>`, and its value
    /// for `choice`. A resolution is its dots per inch, as GTK stores it.
    pub fn gtk_setting(self, choice: &str) -> Option<(&'static str, String)> {
        match self {
            Self::Quality => None,
            Self::Resolution => {
                let dpi = choice.split(|c: char| !c.is_ascii_digit()).next()?;
                (!dpi.is_empty()).then(|| ("resolution", dpi.to_string()))
            }
            Self::MediaType => Some(("media-type", choice.to_string())),
            Self::Tray => Some(("default-source", choice.to_string())),
            Self::OutputBin => Some(("output-bin", choice.to_string())),
        }
    }
}

/// One of the printer's own options and the values it advertises for it.
#[derive(Clone, Debug, PartialEq)]
pub struct Choice {
    /// What `lp -o` takes as the option name.
    pub name: String,
    /// The printer's name for the option, translated when CUPS has a translation.
    pub label: String,
    pub role: Role,
    /// The advertised values, at least two.
    pub values: Vec<String>,
    /// Index into `values` of the printer's own default.
    pub default: usize,
}

impl Choice {
    pub fn position(&self, value: &str) -> Option<usize> {
        self.values.iter().position(|v| v == value)
    }

    /// A value as shown to the user. IPP `print-quality` carries enum numbers.
    pub fn value_label(&self, value: &str) -> String {
        if self.name == "print-quality" {
            match value {
                "3" => return rust_i18n::t!("print.quality_draft").into_owned(),
                "4" => return rust_i18n::t!("print.quality_normal").into_owned(),
                "5" => return rust_i18n::t!("print.quality_high").into_owned(),
                _ => {}
            }
        }
        humanise(value)
    }
}

/// A keyword written for people: `PlainPaper` → `Plain Paper`, `600dpi` → `600 dpi`,
/// `stationery-inkjet` → `Stationery inkjet`.
fn humanise(keyword: &str) -> String {
    if let Some(number) = keyword.strip_suffix("dpi")
        && number.starts_with(|c: char| c.is_ascii_digit())
    {
        return format!("{number} dpi");
    }
    let mut out = String::with_capacity(keyword.len() + 2);
    let mut previous: Option<char> = None;
    for c in keyword.chars() {
        if c == '-' || c == '_' {
            if !out.ends_with(' ') {
                out.push(' ');
            }
            previous = Some(' ');
            continue;
        }
        let after_lower = previous.is_some_and(char::is_lowercase);
        if after_lower && (c.is_uppercase() || c.is_ascii_digit()) {
            out.push(' ');
        }
        out.push(c);
        previous = Some(c);
    }
    let mut chars = out.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().chain(chars).collect(),
        None => String::new(),
    }
}

/// Whether `text` can be an option name or value on an `lp -o` line unchanged.
fn is_token(text: &str) -> bool {
    !text.is_empty()
        && text
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '+'))
}

/// What `lpoptions -l` says a printer can do.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Caps {
    pub media: Vec<Media>,
    /// Index of the printer's default paper in `media`.
    pub default_media: usize,
    /// The default two-sided mode when the printer can print on both sides.
    pub duplex: Option<Duplex>,
    /// Present when the printer offers both colour and monochrome.
    pub color: Option<ColorCaps>,
    /// The printer's other options worth offering, in the order the dialog shows them.
    pub options: Vec<Choice>,
}

impl Caps {
    /// Sizes for a destination that does not publish its own (a file).
    pub fn standard() -> Self {
        let media = STANDARD
            .iter()
            .map(|s| Media::from_value(s.0[0]))
            .collect::<Vec<_>>();
        let default_media = usually_letter()
            .then(|| media.iter().position(|m| m.label == "Letter"))
            .flatten()
            .unwrap_or(0);
        Self {
            media,
            default_media,
            ..Self::default()
        }
    }
}

/// Whether the user's locale uses US Letter paper.
fn usually_letter() -> bool {
    ["LC_ALL", "LC_PAPER", "LANG"]
        .iter()
        .find_map(|v| std::env::var(v).ok().filter(|s| !s.is_empty()))
        .is_some_and(|l| {
            ["_US", "_CA", "_MX", "_PH", "_CL", "_CO"]
                .iter()
                .any(|c| l.contains(c))
        })
}

/// One `lpoptions -l` line: `Name/Label: a *b c`.
struct OptionLine<'a> {
    name: &'a str,
    label: &'a str,
    values: Vec<&'a str>,
    default: Option<&'a str>,
}

fn option_lines(output: &str) -> Vec<OptionLine<'_>> {
    output
        .lines()
        .filter_map(|line| {
            let (key, rest) = line.split_once(':')?;
            let (name, label) = key.split_once('/').unwrap_or((key, ""));
            let (name, label) = (name.trim(), label.trim());
            let mut default = None;
            let values = rest
                .split_whitespace()
                .map(|v| match v.strip_prefix('*') {
                    Some(d) => {
                        default = Some(d);
                        d
                    }
                    None => v,
                })
                .collect();
            Some(OptionLine {
                name,
                label,
                values,
                default,
            })
        })
        .collect()
}

fn classify_color(value: &str) -> Option<bool> {
    match value.to_lowercase().as_str() {
        "rgb" | "cmyk" | "cmy" | "color" | "colour" | "fullcolor" => Some(true),
        "gray" | "grey" | "kgray" | "grayscale" | "monochrome" | "mono" | "black" => Some(false),
        _ => None,
    }
}

/// The printer's own choice behind an option line, when it is one worth offering and every
/// value is safe to pass to `lp`.
fn choice(line: &OptionLine<'_>) -> Option<Choice> {
    let role = Role::of(line.name).filter(|_| is_token(line.name))?;
    let mut values: Vec<String> = Vec::new();
    for value in &line.values {
        if value.to_lowercase().starts_with("custom") || !is_token(value) {
            continue;
        }
        if !values.iter().any(|v| v == value) {
            values.push((*value).to_string());
        }
    }
    if values.len() < 2 {
        return None;
    }
    let default = line
        .default
        .and_then(|d| values.iter().position(|v| v == d))
        .unwrap_or(0);
    Some(Choice {
        name: line.name.to_string(),
        label: if line.label.is_empty() {
            humanise(line.name)
        } else {
            line.label.to_string()
        },
        role,
        values,
        default,
    })
}

pub fn parse_options(output: &str) -> Caps {
    let lines = option_lines(output);
    let find = |names: &[&str]| {
        names
            .iter()
            .find_map(|n| lines.iter().find(|l| l.name.eq_ignore_ascii_case(n)))
    };

    let mut caps = Caps::default();
    if let Some(line) = find(&["PageSize", "media"]) {
        caps.media = line
            .values
            .iter()
            .filter(|v| !v.to_lowercase().starts_with("custom"))
            .map(|v| Media::from_value(v))
            .collect();
        caps.default_media = line
            .default
            .and_then(|d| caps.media.iter().position(|m| m.value == d))
            .unwrap_or(0);
    }

    if let Some(line) = find(&["Duplex", "sides"]) {
        let modes: Vec<Duplex> = line
            .values
            .iter()
            .filter_map(|v| Duplex::classify(v))
            .collect();
        if modes.iter().any(|m| *m != Duplex::Simplex) {
            caps.duplex = Some(
                line.default
                    .and_then(Duplex::classify)
                    .unwrap_or(Duplex::Simplex),
            );
        }
    }

    if let Some(line) = find(&["ColorModel", "print-color-mode"]) {
        let pick = |want: bool| {
            line.values
                .iter()
                .find(|v| classify_color(v) == Some(want))
                .map(|v| v.to_string())
        };
        let (color, mono) = (pick(true), pick(false));
        if color.is_some() && mono.is_some() {
            caps.color = Some(ColorCaps {
                option: line.name.to_string(),
                default_color: match line.default {
                    Some("auto") => true,
                    Some(d) => classify_color(d).unwrap_or(true),
                    None => true,
                },
                color,
                mono,
            });
        }
    }

    for line in &lines {
        if let Some(choice) = choice(line)
            && !caps.options.iter().any(|c| c.name == choice.name)
        {
            caps.options.push(choice);
        }
    }
    // Stable, so options of one role keep the printer's order.
    caps.options.sort_by_key(|c| c.role);
    caps
}

/// What a PPD says about one of its paper sizes, in millimetres.
#[derive(Debug, PartialEq)]
struct PpdPaper {
    /// Portrait: width first, the shorter side.
    size: (f64, f64),
    margins: Option<Margins>,
}

/// The paper sizes a PPD declares through `*PaperDimension`, with the hardware margins
/// its `*ImageableArea` leaves (both in PostScript points, origin bottom left).
fn parse_ppd_paper(mut ppd: impl BufRead) -> HashMap<String, PpdPaper> {
    const POINT: f64 = 25.4 / 72.0;
    let mut dimensions: HashMap<String, (f64, f64)> = HashMap::new();
    let mut areas: HashMap<String, [f64; 4]> = HashMap::new();
    let mut line = Vec::new();
    loop {
        line.clear();
        match ppd.read_until(b'\n', &mut line) {
            Ok(0) | Err(_) => break,
            Ok(_) => {}
        }
        let is_dimension = line.starts_with(b"*PaperDimension ");
        if !is_dimension && !line.starts_with(b"*ImageableArea ") {
            continue;
        }
        let text = String::from_utf8_lossy(&line);
        let Some((key, value)) = text.split_once(':') else {
            continue;
        };
        let Some(name) = key.split_whitespace().nth(1) else {
            continue;
        };
        let name = name.split('/').next().unwrap_or(name).to_string();
        let numbers: Vec<f64> = value
            .trim()
            .trim_matches('"')
            .split_whitespace()
            .filter_map(|n| n.parse().ok())
            .collect();
        match (is_dimension, numbers.as_slice()) {
            (true, &[w, h]) => {
                dimensions.insert(name, (w, h));
            }
            (false, &[llx, lly, urx, ury]) => {
                areas.insert(name, [llx, lly, urx, ury]);
            }
            _ => {}
        }
    }
    let mm = |points: f64| (points * POINT).max(0.0);
    dimensions
        .into_iter()
        .map(|(name, (w, h))| {
            let margins = areas.get(&name).map(|&[llx, lly, urx, ury]| Margins {
                top: mm(h - ury),
                bottom: mm(lly),
                left: mm(llx),
                right: mm(w - urx),
            });
            let size = normalised(mm(w), mm(h));
            (name, PpdPaper { size, margins })
        })
        .collect()
}

/// The socket `cupsd` listens on: `CUPS_SERVER` when it names one, else the system's.
fn cups_socket() -> PathBuf {
    std::env::var_os("CUPS_SERVER")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .unwrap_or_else(|| "/run/cups/cups.sock".into())
}

/// The paper sizes and hardware margins of the queue `name`, from the PPD the CUPS daemon
/// serves for it. The PPD files on disk are readable by the `lp` group only, the daemon
/// hands the same document to every local user. Empty when it cannot be fetched.
fn fetch_paper(name: &str) -> HashMap<String, PpdPaper> {
    // Queue names are plain; anything else would need escaping in the request line.
    if name.is_empty()
        || !name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_.@+".contains(&b))
    {
        return HashMap::new();
    }
    let fetch = || -> io::Result<HashMap<String, PpdPaper>> {
        let mut stream = UnixStream::connect(cups_socket())?;
        stream.set_read_timeout(Some(Duration::from_secs(5)))?;
        stream.set_write_timeout(Some(Duration::from_secs(5)))?;
        write!(
            stream,
            "GET /printers/{name}.ppd HTTP/1.0\r\nHost: localhost\r\nConnection: close\r\n\r\n"
        )?;
        let mut reader = BufReader::new(stream);
        let mut status = String::new();
        reader.read_line(&mut status)?;
        if status.split_whitespace().nth(1) != Some("200") {
            return Err(io::Error::other(format!("CUPS answered {}", status.trim())));
        }
        // The headers end at the first empty line.
        loop {
            let mut header = String::new();
            if reader.read_line(&mut header)? == 0 {
                return Err(io::ErrorKind::UnexpectedEof.into());
            }
            if header.trim().is_empty() {
                break;
            }
        }
        Ok(parse_ppd_paper(reader))
    };
    fetch().unwrap_or_else(|e| {
        log::debug!("no PPD for {name}: {e}");
        HashMap::new()
    })
}

/// What the printer `name` can do; nothing special when it cannot be asked. Blocking.
pub fn fetch_caps(name: &str) -> Caps {
    match run_localised("lpoptions", &["-p", name, "-l"]) {
        Ok(out) if out.status.success() => {
            let mut caps = parse_options(&stdout(&out));
            let paper = fetch_paper(name);
            for media in &mut caps.media {
                if let Some(found) = paper.get(&media.value) {
                    // A name the table does not know still gets its size, without which
                    // the app cannot lay out for it.
                    media.size = media.size.or(Some(found.size));
                    media.margins = found.margins;
                }
            }
            caps
        }
        Ok(out) => {
            log::warn!(
                "lpoptions -p {name} -l failed: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            );
            Caps::default()
        }
        Err(e) => {
            log::warn!("cannot run lpoptions: {e}");
            Caps::default()
        }
    }
}

/// Runs `lp` with `args`, the document being read from `input`. Blocking.
pub fn print(args: &[String], input: OwnedFd) -> Result<(), String> {
    // A document written through the descriptor may have left it at the end.
    let _ = nix::unistd::lseek(&input, 0, nix::unistd::Whence::SeekSet);
    let mut lp = Command::new("lp");
    lp.args(args).env("LC_ALL", "C").stdin(Stdio::from(input));
    let output =
        output_within(lp, Duration::from_secs(120)).map_err(|e| format!("cannot run lp: {e}"))?;
    if output.status.success() {
        log::info!("{}", String::from_utf8_lossy(&output.stdout).trim());
        Ok(())
    } else {
        Err(format!(
            "lp failed ({}): {}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lists_destinations_and_default() {
        assert_eq!(
            parse_destinations("Office_Laser\nHP_@_host\n\n"),
            ["Office_Laser", "HP_@_host"]
        );
        assert_eq!(
            parse_default("system default destination: Office_Laser\n").as_deref(),
            Some("Office_Laser")
        );
        assert_eq!(parse_default("no system default destination\n"), None);
    }

    #[test]
    fn details_carry_state_description_and_location() {
        let text = "\
printer Office_Laser is idle.  enabled since Thu 10 Dec 2026 10:00:00
\tForm mounted:
\tDescription: Office laser
\tLocation: Second floor
\tConnection: direct
printer Plotter now printing Plotter-12.  enabled since Thu 10 Dec 2026 10:00:00
\tDescription:
printer Old disabled since Thu 10 Dec 2026 10:00:00 -
\tLocation: Cellar
";
        let d = parse_details(text);
        assert_eq!(d["Office_Laser"].state, State::Idle);
        assert_eq!(
            d["Office_Laser"].description.as_deref(),
            Some("Office laser")
        );
        assert_eq!(d["Office_Laser"].location.as_deref(), Some("Second floor"));
        assert_eq!(d["Plotter"].state, State::Printing);
        assert_eq!(d["Plotter"].description, None);
        assert_eq!(d["Old"].state, State::Paused);
        assert_eq!(d["Old"].location.as_deref(), Some("Cellar"));
    }

    #[test]
    fn media_names_resolve_to_pwg_names_and_sizes() {
        let a4 = Media::from_value("A4");
        assert_eq!(a4.pwg, "iso_a4_210x297mm");
        assert_eq!(a4.size, Some((210.0, 297.0)));
        let letter = Media::from_value("Letter");
        assert_eq!(letter.label, "Letter");
        assert_eq!(letter.size, Some((215.9, 279.4)));

        let borderless = Media::from_value("A4.Borderless");
        assert_eq!(borderless.value, "A4.Borderless");
        assert_eq!(borderless.label, "A4 (borderless)");
        assert_eq!(borderless.pwg, "iso_a4_210x297mm");

        let ipp = Media::from_value("na_letter_8.5x11in");
        assert_eq!(ipp.label, "Letter");
        let (w, h) = ipp.size.unwrap();
        assert!((w - 215.9).abs() < 0.01 && (h - 279.4).abs() < 0.01);
        assert_eq!(Media::from_value("iso_a4_210x297mm").label, "A4");
        assert_eq!(
            Media::from_value("om_small-photo_100x150mm").label,
            "Small photo"
        );
        assert_eq!(Media::from_value("na_index-4x6_4x6in").label, "Index 4x6");

        let photo = Media::from_value("4x6");
        assert_eq!(photo.size.map(|(w, _)| w.round()), Some(102.0));
        let points = Media::from_value("w288h432");
        assert_eq!(
            points.size.map(|(w, h)| (w.round(), h.round())),
            Some((102.0, 152.0))
        );
        let jis = Media::from_value("B5");
        assert_eq!(
            (jis.pwg.as_str(), jis.size),
            ("jis_b5_182x257mm", Some((182.0, 257.0)))
        );
        assert_eq!(Media::from_value("ISOB5").size, Some((176.0, 250.0)));
        let odd = Media::from_value("Roll");
        assert_eq!((odd.size, odd.pwg.as_str()), (None, "Roll"));
    }

    #[test]
    fn ppd_options_become_capabilities() {
        let caps = parse_options(
            "\
PageSize/Media Size: Letter Legal *A4 A5 Custom.WIDTHxHEIGHT
Duplex/2-Sided Printing: None *DuplexNoTumble DuplexTumble
ColorModel/Color Model: Gray *RGB
Resolution/Resolution: 300dpi *600dpi
",
        );
        let names: Vec<&str> = caps.media.iter().map(|m| m.label.as_str()).collect();
        assert_eq!(names, ["Letter", "Legal", "A4", "A5"]);
        assert_eq!(caps.media[caps.default_media].value, "A4");
        assert_eq!(caps.duplex, Some(Duplex::Horizontal));
        let color = caps.color.unwrap();
        assert_eq!(color.option, "ColorModel");
        assert_eq!(color.color.as_deref(), Some("RGB"));
        assert_eq!(color.mono.as_deref(), Some("Gray"));
        assert!(color.default_color);
    }

    #[test]
    fn ipp_options_become_capabilities() {
        let caps = parse_options(
            "\
PageSize/Media Size: *iso_a4_210x297mm na_letter_8.5x11in
sides/2-Sided Printing: one-sided two-sided-long-edge *two-sided-short-edge
print-color-mode/Print Color Mode: *auto color monochrome
",
        );
        assert_eq!(caps.media.len(), 2);
        assert_eq!(caps.duplex, Some(Duplex::Vertical));
        let color = caps.color.unwrap();
        assert_eq!(color.option, "print-color-mode");
        assert_eq!(color.color.as_deref(), Some("color"));
        assert_eq!(color.mono.as_deref(), Some("monochrome"));
        assert!(color.default_color);
    }

    #[test]
    fn printers_without_the_choice_hide_it() {
        let caps = parse_options(
            "\
PageSize/Media Size: *Letter
Duplex/Duplex: *None
ColorModel/Color: *Gray
",
        );
        assert_eq!(caps.duplex, None);
        assert_eq!(caps.color, None);
        assert_eq!(parse_options("garbage\n"), Caps::default());
    }

    /// What `lpoptions -p Office_Laser -l` prints for a PPD queue.
    const PPD_OPTIONS: &str = "\
PageSize/Media Size: Letter Legal *A4 Custom.WIDTHxHEIGHT
InputSlot/Media Source: *Auto Tray1 Tray2 Manual
MediaType/Media Type: *Plain Thick Recycled PhotoGlossy
OutputBin/Output Bin: *Upper Rear
Resolution/Output Resolution: 300dpi *600dpi 1200dpi 600x1200dpi
cupsPrintQuality/Quality: Draft *Normal High
Duplex/2-Sided Printing: *None DuplexNoTumble DuplexTumble
ColorModel/Color Model: Gray *RGB
Collate/Collate: True *False
";

    #[test]
    fn printer_options_become_choices() {
        let caps = parse_options(PPD_OPTIONS);
        let found: Vec<(&str, Role, usize)> = caps
            .options
            .iter()
            .map(|c| (c.name.as_str(), c.role, c.default))
            .collect();
        // Ordered by role; the options the dialog handles itself or ignores are not there.
        assert_eq!(
            found,
            [
                ("cupsPrintQuality", Role::Quality, 1),
                ("Resolution", Role::Resolution, 1),
                ("MediaType", Role::MediaType, 0),
                ("InputSlot", Role::Tray, 0),
                ("OutputBin", Role::OutputBin, 0),
            ]
        );
        let tray = &caps.options[3];
        assert_eq!(tray.label, "Media Source");
        assert_eq!(tray.values, ["Auto", "Tray1", "Tray2", "Manual"]);
        assert_eq!(tray.position("Tray2"), Some(2));
        assert_eq!(tray.position("Tray9"), None);
        assert_eq!(caps.media.len(), 3);
        assert_eq!(caps.duplex, Some(Duplex::Simplex));
    }

    #[test]
    fn ipp_queue_options_become_choices() {
        let caps = parse_options(
            "\
PageSize/Media Size: *iso_a4_210x297mm
media-type/Media Type: *stationery stationery-inkjet photographic-glossy
media-source/Media Source: *auto tray-1 manual
print-quality/Print Quality: 3 *4 5
printer-resolution/Printer Resolution: 300dpi *600dpi
",
        );
        let names: Vec<&str> = caps.options.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(
            names,
            [
                "print-quality",
                "printer-resolution",
                "media-type",
                "media-source"
            ]
        );
        let quality = &caps.options[0];
        assert_eq!((quality.values.len(), quality.default), (3, 1));
        assert_eq!(caps.options[1].values, ["300dpi", "600dpi"]);
    }

    #[test]
    fn unsafe_or_pointless_options_are_not_offered() {
        let caps = parse_options(
            "\
InputSlot/Media Source: *Auto Tray1 Tray2,Duplex=Yes \"evil\" a\\b
MediaType/Media Type: *Plain
OutputBin/Output Bin: *Upper Upper Custom.Bin
Resolution/Resolution: *Cust\u{e9}
",
        );
        // "Tray2,Duplex=Yes" and the quoted values would split or add `lp` options.
        assert_eq!(caps.options.len(), 1);
        assert_eq!(caps.options[0].name, "InputSlot");
        assert_eq!(caps.options[0].values, ["Auto", "Tray1"]);
        // Duplicates and custom sizes leave the bin with one value, so it is no choice.
        assert!(!caps.options.iter().any(|c| c.name == "OutputBin"));
        assert!(!is_token("a b"));
        assert!(!is_token("x=y"));
        assert!(!is_token(""));
        assert!(is_token("600x600dpi"));
        assert!(is_token("two-sided-long-edge"));
    }

    #[test]
    fn option_values_read_well() {
        assert_eq!(humanise("PlainPaper"), "Plain Paper");
        assert_eq!(humanise("600dpi"), "600 dpi");
        assert_eq!(humanise("600x1200dpi"), "600x1200 dpi");
        assert_eq!(humanise("stationery-inkjet"), "Stationery inkjet");
        assert_eq!(humanise("Tray1"), "Tray 1");
        assert_eq!(humanise("auto"), "Auto");
        assert_eq!(humanise("RGB"), "RGB");
        let quality = &parse_options("print-quality/Print Quality: 3 *4 5\n").options[0];
        assert_eq!(quality.value_label("3"), "Draft");
        assert_eq!(quality.value_label("5"), "High");
    }

    #[test]
    fn gtk_settings_mirror_the_choices() {
        assert_eq!(
            Role::Resolution.gtk_setting("600x1200dpi"),
            Some(("resolution", "600".into()))
        );
        assert_eq!(Role::Resolution.gtk_setting("Best"), None);
        assert_eq!(
            Role::Tray.gtk_setting("Tray1"),
            Some(("default-source", "Tray1".into()))
        );
        assert_eq!(Role::Quality.gtk_setting("High"), None);
    }

    #[test]
    fn ppd_gives_the_hardware_margins_per_paper() {
        let ppd = "\
*PPD-Adobe: \"4.3\"
*PageSize A4/A4: \"<</PageSize[595 842]>>setpagedevice\"
*PaperDimension A4/A4: \"595 842\"
*ImageableArea A4/A4: \"11.8 12.2 583.2 829.8\"
*PaperDimension Letter/US Letter: \"612 792\"
*ImageableArea Letter/US Letter: \"18 36 594 756\"
*PaperDimension Orphan: \"100 100\"
*ImageableArea Broken: \"1 2 3\"
";
        let paper = parse_ppd_paper(ppd.as_bytes());
        let close = |a: f64, b: f64| (a - b).abs() < 0.01;
        let a4 = paper["A4"].margins.unwrap();
        assert!(close(a4.left, 4.16) && close(a4.bottom, 4.30));
        assert!(close(a4.right, 4.16) && close(a4.top, 4.30));
        let letter = paper["Letter"].margins.unwrap();
        assert!(close(letter.left, 6.35) && close(letter.right, 6.35));
        assert!(close(letter.bottom, 12.7) && close(letter.top, 12.7));
        // A size without an imageable area is still a size.
        let (w, h) = paper["Orphan"].size;
        assert!(close(w, 35.28) && close(h, 35.28));
        assert_eq!(paper["Orphan"].margins, None);
        assert_eq!(paper.len(), 3);
    }

    /// Needs a running CUPS daemon: `XDPG_LIVE_PRINTER` names a queue with a PPD that has
    /// a `Resolution` option. For a daemon of your own, point `CUPS_SERVER` at its socket and
    /// `CUPS_SERVERROOT` at its configuration, so `lpoptions` finds the PPD.
    /// Run with `cargo test --locked live_queue -- --ignored`.
    #[test]
    #[ignore = "needs a CUPS queue named by XDPG_LIVE_PRINTER"]
    fn live_queue_offers_its_options_and_margins() {
        let name = std::env::var("XDPG_LIVE_PRINTER").expect("XDPG_LIVE_PRINTER");
        let caps = fetch_caps(&name);
        assert!(!caps.media.is_empty(), "no paper sizes");
        assert!(
            caps.options.iter().any(|c| c.role == Role::Resolution),
            "{:?}",
            caps.options
        );
        let with_margins = caps.media.iter().filter(|m| m.margins.is_some()).count();
        assert!(with_margins > 0, "no margins from the PPD");
        for choice in &caps.options {
            assert!(is_token(&choice.name) && choice.values.iter().all(|v| is_token(v)));
        }
    }

    #[test]
    fn duplex_settings_round_trip() {
        for d in [Duplex::Simplex, Duplex::Horizontal, Duplex::Vertical] {
            assert_eq!(Duplex::from_setting(d.setting()), Some(d));
        }
        assert_eq!(Duplex::from_setting("both"), None);
        assert_eq!(Duplex::Vertical.sides(), "two-sided-short-edge");
    }
}
