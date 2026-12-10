//! CUPS through its command-line tools: which printers exist, what each one can do, and
//! handing a document to `lp`.
//!
//! `LC_ALL=C` keeps the tools' output in the English form the parsers expect.

use std::{
    collections::HashMap,
    io,
    os::fd::OwnedFd,
    process::{Command, Output, Stdio},
};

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
    Command::new(program)
        .args(args)
        .env("LC_ALL", "C")
        .stdin(Stdio::null())
        .output()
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
    (&["ISOB5", "B5"], "iso_b5_176x250mm", "B5", 176.0, 250.0),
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
            };
        }
        match parse_dimensions(base) {
            Some((w, h)) => Self {
                value: value.into(),
                label: with_variant(base.to_string()),
                pwg: format!("custom_{base}_{w:.0}x{h:.0}mm"),
                size: Some((w, h)),
            },
            None => Self {
                value: value.into(),
                label: with_variant(base.to_string()),
                pwg: value.into(),
                size: None,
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
    values: Vec<&'a str>,
    default: Option<&'a str>,
}

fn option_lines(output: &str) -> Vec<OptionLine<'_>> {
    output
        .lines()
        .filter_map(|line| {
            let (key, rest) = line.split_once(':')?;
            let name = key.split('/').next()?.trim();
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
    caps
}

/// What the printer `name` can do; nothing special when it cannot be asked. Blocking.
pub fn fetch_caps(name: &str) -> Caps {
    match run("lpoptions", &["-p", name, "-l"]) {
        Ok(out) if out.status.success() => parse_options(&stdout(&out)),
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
    let output = Command::new("lp")
        .args(args)
        .env("LC_ALL", "C")
        .stdin(Stdio::from(input))
        .output()
        .map_err(|e| format!("cannot run lp: {e}"))?;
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

    #[test]
    fn duplex_settings_round_trip() {
        for d in [Duplex::Simplex, Duplex::Horizontal, Duplex::Vertical] {
            assert_eq!(Duplex::from_setting(d.setting()), Some(d));
        }
        assert_eq!(Duplex::from_setting("both"), None);
        assert_eq!(Duplex::Vertical.sides(), "two-sided-short-edge");
    }
}
