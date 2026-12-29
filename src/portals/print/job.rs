//! What the user asked to print and how it maps onto GTK-style print settings, the page
//! setup, and `lp` arguments.
//!
//! The printer's own options travel as `cups-<option>` settings, the way GTK stores them, so
//! an app that hands the settings back gets the same choices; the ones GTK has a key for
//! (resolution, media type, tray, output bin) are mirrored there too. Only options that
//! differ from the printer's default reach `lp -o`, and only with values the printer
//! advertised. The `scale` setting is returned for the app to apply while it renders; it is
//! never sent to CUPS, which would scale a second time.

use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};

use super::cups::{Duplex, Media, Role};

/// The name GTK gives the printer that writes a file.
pub const FILE_PRINTER: &str = "Print to File";

/// Margins used when the app sent none, in millimetres.
const DEFAULT_MARGIN: f64 = 4.23;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FileFormat {
    Pdf,
    Ps,
    Svg,
}

impl FileFormat {
    pub const ALL: [Self; 3] = [Self::Pdf, Self::Ps, Self::Svg];

    pub fn parse(text: &str) -> Option<Self> {
        match text.to_lowercase().as_str() {
            "pdf" => Some(Self::Pdf),
            "ps" => Some(Self::Ps),
            "svg" => Some(Self::Svg),
            _ => None,
        }
    }

    pub fn extension(self) -> &'static str {
        match self {
            Self::Pdf => "pdf",
            Self::Ps => "ps",
            Self::Svg => "svg",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Pdf => "PDF",
            Self::Ps => "PostScript",
            Self::Svg => "SVG",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PagesMode {
    All,
    Current,
    Selection,
    Ranges,
}

impl PagesMode {
    fn setting(self) -> &'static str {
        match self {
            Self::All => "all",
            Self::Current => "current",
            Self::Selection => "selection",
            Self::Ranges => "ranges",
        }
    }

    fn from_setting(text: &str) -> Option<Self> {
        match text {
            "all" => Some(Self::All),
            "current" => Some(Self::Current),
            "selection" => Some(Self::Selection),
            "ranges" => Some(Self::Ranges),
            _ => None,
        }
    }
}

/// Page ranges, 1-based and inclusive.
pub type Ranges = Vec<(u32, u32)>;

/// Parses what the user typed: `1-3, 5, 8-10`. `None` when it is empty or malformed.
pub fn parse_ranges(text: &str) -> Option<Ranges> {
    let ranges = text
        .split([',', ';'])
        .map(str::trim)
        .filter(|part| !part.is_empty())
        .map(|part| {
            let (a, b) = match part.split_once(['-', '–']) {
                Some((a, b)) => (a.trim(), b.trim()),
                None => (part, part),
            };
            let (a, b): (u32, u32) = (a.parse().ok()?, b.parse().ok()?);
            (a >= 1 && a <= b).then_some((a, b))
        })
        .collect::<Option<Ranges>>()?;
    (!ranges.is_empty()).then_some(ranges)
}

/// The ranges as shown to the user.
pub fn format_ranges(ranges: &[(u32, u32)]) -> String {
    ranges
        .iter()
        .map(|&(a, b)| {
            if a == b {
                a.to_string()
            } else {
                format!("{a}-{b}")
            }
        })
        .collect::<Vec<_>>()
        .join(", ")
}

/// The `page-ranges` setting: 0-based, `0-2,4`.
fn format_gtk_ranges(ranges: &[(u32, u32)]) -> String {
    ranges
        .iter()
        .map(|&(a, b)| {
            if a == b {
                (a - 1).to_string()
            } else {
                format!("{}-{}", a - 1, b - 1)
            }
        })
        .collect::<Vec<_>>()
        .join(",")
}

/// Reads the `page-ranges` setting back into 1-based ranges.
fn parse_gtk_ranges(text: &str) -> Option<Ranges> {
    text.split(',')
        .map(|part| {
            let part = part.trim();
            let (a, b) = part.split_once('-').unwrap_or((part, part));
            let (a, b): (u32, u32) = (a.parse().ok()?, b.parse().ok()?);
            if a <= b {
                Some((a.checked_add(1)?, b.checked_add(1)?))
            } else {
                None
            }
        })
        .collect()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Orientation {
    Portrait,
    Landscape,
    ReversePortrait,
    ReverseLandscape,
}

impl Orientation {
    /// The `orientation` print setting.
    fn setting(self) -> &'static str {
        match self {
            Self::Portrait => "portrait",
            Self::Landscape => "landscape",
            Self::ReversePortrait => "reverse_portrait",
            Self::ReverseLandscape => "reverse_landscape",
        }
    }

    /// The `Orientation` page setup value, hyphenated.
    fn page_setup(self) -> &'static str {
        match self {
            Self::Portrait => "portrait",
            Self::Landscape => "landscape",
            Self::ReversePortrait => "reverse-portrait",
            Self::ReverseLandscape => "reverse-landscape",
        }
    }

    fn parse(text: &str) -> Option<Self> {
        match text.replace('-', "_").as_str() {
            "portrait" => Some(Self::Portrait),
            "landscape" => Some(Self::Landscape),
            "reverse_portrait" => Some(Self::ReversePortrait),
            "reverse_landscape" => Some(Self::ReverseLandscape),
            _ => None,
        }
    }

    pub fn is_landscape(self) -> bool {
        matches!(self, Self::Landscape | Self::ReverseLandscape)
    }

    /// Switches between portrait and landscape, keeping a reversed variant as it is
    /// when the family does not change.
    pub fn with_landscape(self, landscape: bool) -> Self {
        match (self.is_landscape() == landscape, landscape) {
            (true, _) => self,
            (false, true) => Self::Landscape,
            (false, false) => Self::Portrait,
        }
    }
}

/// Where the job goes.
#[derive(Clone, Debug, PartialEq)]
pub enum Destination {
    Printer(String),
    File { format: FileFormat, path: PathBuf },
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Margins {
    pub top: f64,
    pub bottom: f64,
    pub left: f64,
    pub right: f64,
}

impl Default for Margins {
    fn default() -> Self {
        Self {
            top: DEFAULT_MARGIN,
            bottom: DEFAULT_MARGIN,
            left: DEFAULT_MARGIN,
            right: DEFAULT_MARGIN,
        }
    }
}

impl Margins {
    /// The margins of a page that is turned to `orientation`, from those of the same paper
    /// held upright: turning it a quarter moves each edge to the next side.
    pub fn oriented(self, orientation: Orientation) -> Self {
        let Self {
            top,
            bottom,
            left,
            right,
        } = self;
        match orientation {
            Orientation::Portrait => self,
            Orientation::ReversePortrait => Self {
                top: bottom,
                bottom: top,
                left: right,
                right: left,
            },
            Orientation::Landscape => Self {
                top: right,
                bottom: left,
                left: top,
                right: bottom,
            },
            Orientation::ReverseLandscape => Self {
                top: left,
                bottom: right,
                left: bottom,
                right: top,
            },
        }
    }
}

/// The smallest and largest `scale` setting, in percent.
const SCALE_RANGE: std::ops::RangeInclusive<f64> = 1.0..=1000.0;

/// The scale typed by the user, in whole percent: apps read the setting as an integer.
/// `None` when it is not a number in range.
pub fn parse_scale(text: &str) -> Option<f64> {
    text.trim()
        .parse::<f64>()
        .ok()
        .filter(|v| SCALE_RANGE.contains(v))
        .map(f64::round)
}

/// The `scale` setting: `100`, `88`.
pub fn format_scale(scale: f64) -> String {
    scale.to_string()
}

/// One of the printer's own options as the user left it.
#[derive(Clone, Debug, PartialEq)]
pub struct Selected {
    pub name: String,
    pub value: String,
    pub role: Role,
    /// Whether `value` is what the printer does anyway; such options are not sent to `lp`.
    pub is_default: bool,
}

/// A finished print dialog: everything needed to produce the settings, the page setup
/// and the `lp` command line.
#[derive(Clone, Debug, PartialEq)]
pub struct Job {
    pub destination: Destination,
    pub copies: u32,
    pub collate: bool,
    pub pages: PagesMode,
    /// For [`PagesMode::Ranges`].
    pub ranges: Ranges,
    pub orientation: Orientation,
    pub media: Media,
    /// The paper to ask CUPS for, `None` when the printer did not offer a choice.
    pub lp_media: Option<String>,
    /// `Some` when the printer can print on both sides.
    pub duplex: Option<Duplex>,
    pub color: bool,
    /// The option and value that select colour or monochrome on this printer.
    pub color_option: Option<(String, String)>,
    pub margins: Margins,
    /// The page scale in percent, applied by the app.
    pub scale: f64,
    /// The printer's own options; empty for a file.
    pub options: Vec<Selected>,
    /// Settings the dialog does not edit, handed back as received.
    pub extra: BTreeMap<String, String>,
}

/// Keys the dialog sets itself; the rest of the incoming settings are kept.
const OWN_KEYS: &[&str] = &[
    "printer",
    "n-copies",
    "collate",
    "print-pages",
    "page-ranges",
    "orientation",
    "paper-format",
    "paper-width",
    "paper-height",
    "duplex",
    "use-color",
    "scale",
    "resolution",
    "media-type",
    "default-source",
    "output-bin",
    "output-uri",
    "output-file-format",
    "output-basename",
];

impl Job {
    /// The print settings (`a{sv}` of strings) the app gets back.
    pub fn settings(&self) -> BTreeMap<String, String> {
        let mut s = self.extra.clone();
        let mut put = |k: &str, v: String| {
            s.insert(k.to_string(), v);
        };
        match &self.destination {
            Destination::Printer(name) => put("printer", name.clone()),
            Destination::File { format, path } => {
                put("printer", FILE_PRINTER.into());
                put("output-file-format", format.label_setting().into());
                put("output-uri", file_uri(path));
                if let Some(stem) = path.file_stem() {
                    put("output-basename", stem.to_string_lossy().into_owned());
                }
            }
        }
        put("n-copies", self.copies.to_string());
        put("collate", self.collate.to_string());
        put("print-pages", self.pages.setting().into());
        if self.pages == PagesMode::Ranges {
            put("page-ranges", format_gtk_ranges(&self.ranges));
        }
        put("orientation", self.orientation.setting().into());
        put("paper-format", self.media.pwg.clone());
        if let Some((w, h)) = self.media.size {
            put("paper-width", format!("{w:.0}"));
            put("paper-height", format!("{h:.0}"));
        }
        put(
            "duplex",
            self.duplex.unwrap_or(Duplex::Simplex).setting().into(),
        );
        put("use-color", self.color.to_string());
        put("scale", format_scale(self.scale));
        for option in &self.options {
            put(&format!("cups-{}", option.name), option.value.clone());
            if let Some((key, value)) = option.role.gtk_setting(&option.value) {
                put(key, value);
            }
        }
        s
    }

    /// The page setup (`a{sv}`), in millimetres.
    pub fn page_setup(&self) -> PageSetup {
        PageSetup {
            ppd_name: self.lp_media.clone(),
            name: self.media.pwg.clone(),
            display_name: self.media.label.clone(),
            size: self.media.size,
            margins: self.margins,
            orientation: self.orientation.page_setup(),
        }
    }

    /// Forgets the page selection and order of a job whose document the app rendered after
    /// `PreparePrint`: GTK already applied `page-ranges`, `page-set` and `reverse` to it, and
    /// CUPS would apply them a second time. Copies and number-up stay the printer's work.
    pub fn leave_pages_to_app(&mut self) {
        self.pages = PagesMode::All;
        self.ranges.clear();
        self.extra.remove("reverse");
        self.extra.remove("page-set");
    }

    /// The arguments for `lp`, for a printer destination.
    pub fn lp_args(&self, title: &str) -> Option<Vec<String>> {
        let Destination::Printer(name) = &self.destination else {
            return None;
        };
        let mut args: Vec<String> = ["-d", name, "-n"].map(String::from).into();
        args.push(self.copies.to_string());
        args.extend(["-t".into(), title.to_string()]);
        let mut option = |k: &str, v: String| {
            args.push("-o".into());
            args.push(format!("{k}={v}"));
        };
        if let Some(media) = &self.lp_media {
            option("media", media.clone());
        }
        if let Some(duplex) = self.duplex {
            option("sides", duplex.sides().into());
        }
        if let Some((k, v)) = &self.color_option {
            option(k, v.clone());
        }
        for selected in self.options.iter().filter(|o| !o.is_default) {
            option(&selected.name, selected.value.clone());
        }
        if self.pages == PagesMode::Ranges {
            let ranges = self
                .ranges
                .iter()
                .map(|&(a, b)| {
                    if a == b {
                        a.to_string()
                    } else {
                        format!("{a}-{b}")
                    }
                })
                .collect::<Vec<_>>()
                .join(",");
            option("page-ranges", ranges);
        }
        if self.copies > 1 {
            option(
                "multiple-document-handling",
                if self.collate {
                    "separate-documents-collated-copies"
                } else {
                    "separate-documents-uncollated-copies"
                }
                .into(),
            );
        }
        if let Some(n) = self
            .extra
            .get("number-up")
            .and_then(|n| n.parse::<u32>().ok())
            && n > 1
        {
            option("number-up", n.to_string());
        }
        if self.extra.get("reverse").is_some_and(|r| r == "true") {
            option("outputorder", "reverse".into());
        }
        if let Some(set) = self.extra.get("page-set")
            && (set == "even" || set == "odd")
        {
            option("page-set", set.clone());
        }
        // GTK's own quality setting yields to a quality the printer offered.
        let quality = match self.extra.get("quality").map(String::as_str) {
            Some("draft" | "low") => Some("3"),
            Some("normal") => Some("4"),
            Some("high") => Some("5"),
            _ => None,
        };
        if let Some(q) = quality
            && !self.options.iter().any(|o| o.role == Role::Quality)
        {
            option("print-quality", q.into());
        }
        Some(args)
    }
}

impl FileFormat {
    /// The `output-file-format` setting.
    fn label_setting(self) -> &'static str {
        match self {
            Self::Pdf => "pdf",
            Self::Ps => "ps",
            Self::Svg => "svg",
        }
    }
}

/// The `page-setup` result.
#[derive(Clone, Debug, PartialEq)]
pub struct PageSetup {
    pub ppd_name: Option<String>,
    pub name: String,
    pub display_name: String,
    /// Portrait width and height in millimetres, when known.
    pub size: Option<(f64, f64)>,
    pub margins: Margins,
    pub orientation: &'static str,
}

fn file_uri(path: &Path) -> String {
    use percent_encoding::{AsciiSet, CONTROLS, utf8_percent_encode};
    const PATH: &AsciiSet = &CONTROLS
        .add(b' ')
        .add(b'"')
        .add(b'#')
        .add(b'%')
        .add(b'<')
        .add(b'>')
        .add(b'?')
        .add(b'`')
        .add(b'{')
        .add(b'}');
    format!(
        "file://{}",
        utf8_percent_encode(&path.to_string_lossy(), PATH)
    )
}

/// The local path of a `file://` URI.
pub fn uri_path(uri: &str) -> Option<PathBuf> {
    let rest = uri.strip_prefix("file://")?;
    let rest = rest.strip_prefix("localhost").unwrap_or(rest);
    Some(PathBuf::from(
        percent_encoding::percent_decode_str(rest)
            .decode_utf8()
            .ok()?
            .into_owned(),
    ))
}

/// How a paper size was described by the app, to find it again in a printer's list.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct PaperHint {
    pub ppd: Option<String>,
    pub pwg: Option<String>,
    /// Portrait width and height in millimetres.
    pub size: Option<(f64, f64)>,
}

impl PaperHint {
    /// The entry of a printer's `list` this describes. Variants such as `A4.Borderless`
    /// share the PWG name and size of the plain paper, so the PPD name is looked for first.
    pub fn position(&self, list: &[Media]) -> Option<usize> {
        self.ppd
            .as_ref()
            .and_then(|ppd| list.iter().position(|m| ppd.eq_ignore_ascii_case(&m.value)))
            .or_else(|| list.iter().position(|m| self.resembles(m)))
    }

    /// Whether `media` has the PWG name or the size described.
    fn resembles(&self, media: &Media) -> bool {
        if let Some(pwg) = &self.pwg {
            // GTK's short names ("iso_a4") are a prefix of the full PWG name.
            let (pwg, full) = (pwg.to_lowercase(), media.pwg.to_lowercase());
            if pwg == full || full.strip_prefix(&pwg).is_some_and(|r| r.starts_with('_')) {
                return true;
            }
        }
        match (self.size, media.size) {
            (Some((w, h)), Some((mw, mh))) => (w - mw).abs() < 1.0 && (h - mh).abs() < 1.0,
            _ => false,
        }
    }
}

/// The starting state of the dialog, from the settings and page setup the app sent.
#[derive(Clone, Debug, PartialEq)]
pub struct Initial {
    pub printer: Option<String>,
    pub copies: u32,
    pub collate: bool,
    pub pages: PagesMode,
    pub ranges: Option<Ranges>,
    pub orientation: Orientation,
    pub paper: Option<PaperHint>,
    pub duplex: Option<Duplex>,
    pub color: Option<bool>,
    pub margins: Margins,
    pub scale: f64,
    /// The printer options (`cups-<option>` settings) the app held, by option name. Whether the
    /// printer offers them is the dialog's to check.
    pub options: BTreeMap<String, String>,
    pub extra: BTreeMap<String, String>,
    pub file_format: Option<FileFormat>,
    pub file_path: Option<PathBuf>,
    pub basename: Option<String>,
}

impl Default for Initial {
    fn default() -> Self {
        Self::new(&BTreeMap::new(), &BTreeMap::new())
    }
}

impl Initial {
    pub fn new(settings: &BTreeMap<String, String>, page_setup: &BTreeMap<String, String>) -> Self {
        let get = |k: &str| {
            settings
                .get(k)
                .map(String::as_str)
                .filter(|s| !s.is_empty())
        };
        let setup = |k: &str| {
            page_setup
                .get(k)
                .map(String::as_str)
                .filter(|s| !s.is_empty())
        };
        let number = |s: Option<&str>| s.and_then(|s| s.parse::<f64>().ok());

        let printer = get("printer").map(str::to_string);
        let copies = get("n-copies")
            .and_then(|c| c.parse::<u32>().ok())
            .filter(|c| (1..=999).contains(c))
            .unwrap_or(1);
        let ranges = get("page-ranges").and_then(parse_gtk_ranges);
        let pages = get("print-pages")
            .and_then(PagesMode::from_setting)
            .unwrap_or(if ranges.is_some() {
                PagesMode::Ranges
            } else {
                PagesMode::All
            });

        let orientation = get("orientation")
            .or(setup("Orientation"))
            .and_then(Orientation::parse)
            .unwrap_or(Orientation::Portrait);

        let size = match (number(setup("Width")), number(setup("Height"))) {
            (Some(w), Some(h)) => Some((w, h)),
            _ => match (number(get("paper-width")), number(get("paper-height"))) {
                (Some(w), Some(h)) => Some((w, h)),
                _ => None,
            },
        }
        .map(|(w, h)| (w.min(h), w.max(h)));
        let ppd = setup("PPDName").map(str::to_string);
        let pwg = setup("Name").or(get("paper-format")).map(str::to_string);
        let paper = (ppd.is_some() || pwg.is_some() || size.is_some()).then_some(PaperHint {
            ppd,
            pwg,
            size,
        });

        let margin = |k: &str| number(setup(k)).unwrap_or(DEFAULT_MARGIN);
        let margins = Margins {
            top: margin("MarginTop"),
            bottom: margin("MarginBottom"),
            left: margin("MarginLeft"),
            right: margin("MarginRight"),
        };

        let options = settings
            .iter()
            .filter_map(|(k, v)| Some((k.strip_prefix("cups-")?.to_string(), v.clone())))
            .collect();

        let extra = settings
            .iter()
            .filter(|(k, _)| {
                !OWN_KEYS.contains(&k.as_str()) && !k.starts_with("cups-") && !k.starts_with("ppd-")
            })
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();

        Self {
            printer,
            copies,
            collate: get("collate").is_none_or(|c| c == "true"),
            pages,
            ranges,
            orientation,
            paper,
            duplex: get("duplex").and_then(Duplex::from_setting),
            color: get("use-color").map(|c| c == "true"),
            margins,
            scale: get("scale").and_then(parse_scale).unwrap_or(100.0),
            options,
            extra,
            file_format: get("output-file-format").and_then(FileFormat::parse),
            file_path: get("output-uri").and_then(uri_path),
            basename: get("output-basename").map(str::to_string),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn map(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    fn a4() -> Media {
        Media::from_value("A4")
    }

    fn job() -> Job {
        Job {
            destination: Destination::Printer("Office_Laser".into()),
            copies: 1,
            collate: true,
            pages: PagesMode::All,
            ranges: Vec::new(),
            orientation: Orientation::Portrait,
            media: a4(),
            lp_media: Some("A4".into()),
            duplex: None,
            color: true,
            color_option: None,
            margins: Margins::default(),
            scale: 100.0,
            options: Vec::new(),
            extra: BTreeMap::new(),
        }
    }

    fn selected(name: &str, value: &str, role: Role, is_default: bool) -> Selected {
        Selected {
            name: name.into(),
            value: value.into(),
            role,
            is_default,
        }
    }

    #[test]
    fn typed_ranges_parse_strictly() {
        assert_eq!(
            parse_ranges("1-3, 5 ;8–10"),
            Some(vec![(1, 3), (5, 5), (8, 10)])
        );
        assert_eq!(parse_ranges(" 7 "), Some(vec![(7, 7)]));
        for bad in [
            "",
            " , ",
            "0",
            "3-1",
            "a",
            "1-",
            "-2",
            "1-2-3",
            "99999999999",
        ] {
            assert_eq!(parse_ranges(bad), None, "{bad:?}");
        }
        assert_eq!(format_ranges(&[(1, 3), (5, 5)]), "1-3, 5");
    }

    #[test]
    fn page_ranges_are_zero_based_in_settings() {
        assert_eq!(format_gtk_ranges(&[(1, 3), (5, 5), (10, 12)]), "0-2,4,9-11");
        assert_eq!(
            parse_gtk_ranges("0-2,4,9-11"),
            Some(vec![(1, 3), (5, 5), (10, 12)])
        );
        assert_eq!(parse_gtk_ranges("2-1"), None);
        assert_eq!(parse_gtk_ranges("x"), None);
        assert_eq!(parse_gtk_ranges(""), None);
    }

    #[test]
    fn settings_use_gtk_keys_and_values() {
        let mut j = job();
        j.copies = 3;
        j.collate = false;
        j.pages = PagesMode::Ranges;
        j.ranges = vec![(1, 3), (5, 5)];
        j.orientation = Orientation::Landscape;
        j.duplex = Some(Duplex::Vertical);
        j.color = false;
        j.scale = 88.0;
        j.extra = map(&[("number-up", "2")]);
        let s = j.settings();
        assert_eq!(s["printer"], "Office_Laser");
        assert_eq!(s["n-copies"], "3");
        assert_eq!(s["collate"], "false");
        assert_eq!(s["print-pages"], "ranges");
        assert_eq!(s["page-ranges"], "0-2,4");
        assert_eq!(s["orientation"], "landscape");
        assert_eq!(s["paper-format"], "iso_a4_210x297mm");
        assert_eq!(
            (s["paper-width"].as_str(), s["paper-height"].as_str()),
            ("210", "297")
        );
        assert_eq!(s["duplex"], "vertical");
        assert_eq!(s["use-color"], "false");
        assert_eq!(s["scale"], "88");
        assert_eq!(s["number-up"], "2");

        let mut all = job();
        all.pages = PagesMode::Current;
        let s = all.settings();
        assert_eq!(s["print-pages"], "current");
        assert!(!s.contains_key("page-ranges"));
        assert_eq!(s["duplex"], "simplex");
    }

    #[test]
    fn file_settings_name_the_output() {
        let mut j = job();
        j.destination = Destination::File {
            format: FileFormat::Pdf,
            path: PathBuf::from("/home/me/My Doc #1.pdf"),
        };
        let s = j.settings();
        assert_eq!(s["printer"], FILE_PRINTER);
        assert_eq!(s["output-file-format"], "pdf");
        assert_eq!(s["output-uri"], "file:///home/me/My%20Doc%20%231.pdf");
        assert_eq!(s["output-basename"], "My Doc #1");
        assert_eq!(
            uri_path(&s["output-uri"]),
            Some(PathBuf::from("/home/me/My Doc #1.pdf"))
        );
        assert_eq!(j.lp_args("t"), None);
    }

    #[test]
    fn page_setup_describes_the_paper() {
        let mut j = job();
        j.orientation = Orientation::ReverseLandscape;
        let p = j.page_setup();
        assert_eq!(p.ppd_name.as_deref(), Some("A4"));
        assert_eq!(p.name, "iso_a4_210x297mm");
        assert_eq!(p.display_name, "A4");
        assert_eq!(p.size, Some((210.0, 297.0)));
        assert_eq!(p.orientation, "reverse-landscape");
    }

    #[test]
    fn lp_arguments_follow_the_job() {
        let mut j = job();
        assert_eq!(
            j.lp_args("Report").unwrap(),
            [
                "-d",
                "Office_Laser",
                "-n",
                "1",
                "-t",
                "Report",
                "-o",
                "media=A4"
            ]
        );

        j.copies = 2;
        j.collate = true;
        j.pages = PagesMode::Ranges;
        j.ranges = vec![(1, 3), (5, 5)];
        j.duplex = Some(Duplex::Horizontal);
        j.color_option = Some(("ColorModel".into(), "Gray".into()));
        j.extra = map(&[
            ("number-up", "2"),
            ("reverse", "true"),
            ("page-set", "odd"),
            ("quality", "high"),
        ]);
        let args = j.lp_args("Report").unwrap();
        let options: Vec<&str> = args
            .windows(2)
            .filter(|w| w[0] == "-o")
            .map(|w| w[1].as_str())
            .collect();
        assert_eq!(
            options,
            [
                "media=A4",
                "sides=two-sided-long-edge",
                "ColorModel=Gray",
                "page-ranges=1-3,5",
                "multiple-document-handling=separate-documents-collated-copies",
                "number-up=2",
                "outputorder=reverse",
                "page-set=odd",
                "print-quality=5",
            ]
        );
        assert_eq!(
            &args[..6],
            ["-d", "Office_Laser", "-n", "2", "-t", "Report"]
        );

        j.lp_media = None;
        j.collate = false;
        j.extra = map(&[("number-up", "1"), ("page-set", "all")]);
        let args = j.lp_args("x").unwrap();
        assert!(!args.iter().any(|a| a.starts_with("media=")));
        assert!(args.contains(
            &"multiple-document-handling=separate-documents-uncollated-copies".to_string()
        ));
        assert!(
            !args
                .iter()
                .any(|a| a.starts_with("number-up") || a.starts_with("page-set"))
        );
    }

    #[test]
    fn a_prepared_document_is_not_paged_a_second_time() {
        let mut j = job();
        j.copies = 2;
        j.pages = PagesMode::Ranges;
        j.ranges = vec![(3, 5)];
        j.extra = map(&[
            ("number-up", "2"),
            ("reverse", "true"),
            ("page-set", "even"),
        ]);
        j.leave_pages_to_app();
        let args = j.lp_args("t").unwrap();
        for gone in ["page-ranges", "outputorder", "page-set"] {
            assert!(!args.iter().any(|a| a.starts_with(gone)), "{args:?}");
        }
        assert!(args.contains(&"number-up=2".to_string()));
        assert_eq!(args[3], "2");
    }

    #[test]
    fn dialog_starts_from_the_apps_settings() {
        let settings = map(&[
            ("printer", "Office_Laser"),
            ("n-copies", "2"),
            ("collate", "false"),
            ("page-ranges", "0-1"),
            ("orientation", "reverse_landscape"),
            ("paper-format", "iso_a4"),
            ("duplex", "horizontal"),
            ("use-color", "false"),
            ("scale", "90"),
            ("cups-Duplex", "DuplexNoTumble"),
        ]);
        let setup = map(&[("Width", "297"), ("Height", "210"), ("MarginTop", "10")]);
        let i = Initial::new(&settings, &setup);
        assert_eq!(i.printer.as_deref(), Some("Office_Laser"));
        assert_eq!(i.copies, 2);
        assert!(!i.collate);
        assert_eq!(i.pages, PagesMode::Ranges);
        assert_eq!(i.ranges, Some(vec![(1, 2)]));
        assert_eq!(i.orientation, Orientation::ReverseLandscape);
        assert_eq!(i.duplex, Some(Duplex::Horizontal));
        assert_eq!(i.color, Some(false));
        assert_eq!(i.margins.top, 10.0);
        assert_eq!(i.margins.left, DEFAULT_MARGIN);
        assert_eq!(i.scale, 90.0);
        assert_eq!(i.options, map(&[("Duplex", "DuplexNoTumble")]));
        assert!(i.extra.is_empty());
        let paper = i.paper.unwrap();
        assert_eq!(paper.size, Some((210.0, 297.0)));
        assert!(paper.resembles(&a4()));
        assert!(!paper.resembles(&Media::from_value("Letter")));
    }

    #[test]
    fn printer_options_round_trip_through_settings() {
        let mut j = job();
        j.options = vec![
            selected("Resolution", "600x600dpi", Role::Resolution, false),
            selected("MediaType", "Plain", Role::MediaType, true),
            selected("InputSlot", "Tray2", Role::Tray, false),
            selected("OutputBin", "Rear", Role::OutputBin, true),
            selected("cupsPrintQuality", "High", Role::Quality, true),
        ];
        let s = j.settings();
        assert_eq!(s["cups-Resolution"], "600x600dpi");
        assert_eq!(s["resolution"], "600");
        assert_eq!(s["cups-MediaType"], "Plain");
        assert_eq!(s["media-type"], "Plain");
        assert_eq!(s["default-source"], "Tray2");
        assert_eq!(s["output-bin"], "Rear");
        assert_eq!(s["cups-cupsPrintQuality"], "High");
        let again = Initial::new(&s, &BTreeMap::new());
        assert_eq!(again.options["Resolution"], "600x600dpi");
        assert_eq!(again.options["InputSlot"], "Tray2");
        assert!(again.extra.is_empty());
    }

    #[test]
    fn only_changed_printer_options_reach_lp() {
        let mut j = job();
        j.options = vec![
            selected("Resolution", "1200dpi", Role::Resolution, false),
            selected("MediaType", "Plain", Role::MediaType, true),
            selected("InputSlot", "Tray2", Role::Tray, false),
        ];
        let args = j.lp_args("t").unwrap();
        let options: Vec<&str> = args
            .windows(2)
            .filter(|w| w[0] == "-o")
            .map(|w| w[1].as_str())
            .collect();
        assert_eq!(
            options,
            ["media=A4", "Resolution=1200dpi", "InputSlot=Tray2"]
        );

        // A quality the printer offers replaces GTK's own setting.
        j.extra = map(&[("quality", "high")]);
        let args = j.lp_args("t").unwrap();
        assert!(args.contains(&"print-quality=5".to_string()));
        j.options = vec![selected("print-quality", "3", Role::Quality, false)];
        let args = j.lp_args("t").unwrap();
        assert!(args.contains(&"print-quality=3".to_string()));
        assert!(!args.contains(&"print-quality=5".to_string()));
        j.options = vec![selected("cupsPrintQuality", "Draft", Role::Quality, false)];
        let args = j.lp_args("t").unwrap();
        assert!(args.contains(&"cupsPrintQuality=Draft".to_string()));
        assert!(!args.iter().any(|a| a.starts_with("print-quality")));
    }

    #[test]
    fn scale_must_be_a_percentage_in_range() {
        assert_eq!(parse_scale(" 87.5 "), Some(88.0));
        for bad in ["", "0", "0.5", "1001", "abc", "NaN", "inf", "-5"] {
            assert_eq!(parse_scale(bad), None, "{bad:?}");
        }
        assert_eq!(format_scale(100.0), "100");
        assert_eq!(
            Initial::new(&map(&[("scale", "5000")]), &BTreeMap::new()).scale,
            100.0
        );
    }

    #[test]
    fn margins_follow_the_orientation() {
        let upright = Margins {
            top: 1.0,
            bottom: 2.0,
            left: 3.0,
            right: 4.0,
        };
        assert_eq!(upright.oriented(Orientation::Portrait), upright);
        let landscape = upright.oriented(Orientation::Landscape);
        assert_eq!(
            (
                landscape.top,
                landscape.bottom,
                landscape.left,
                landscape.right
            ),
            (4.0, 3.0, 1.0, 2.0)
        );
        for o in [
            Orientation::Landscape,
            Orientation::ReversePortrait,
            Orientation::ReverseLandscape,
        ] {
            // Turning back by the opposite orientation restores the upright margins.
            let turned = upright.oriented(o);
            let back = match o {
                Orientation::Landscape => turned.oriented(Orientation::ReverseLandscape),
                Orientation::ReverseLandscape => turned.oriented(Orientation::Landscape),
                _ => turned.oriented(Orientation::ReversePortrait),
            };
            assert_eq!(back, upright, "{o:?}");
        }
    }

    #[test]
    fn empty_input_gives_plain_defaults() {
        let i = Initial::default();
        assert_eq!(
            (i.copies, i.pages, i.orientation),
            (1, PagesMode::All, Orientation::Portrait)
        );
        assert!(i.collate && i.paper.is_none() && i.printer.is_none());
        let bad = Initial::new(
            &map(&[("n-copies", "0"), ("page-ranges", "junk")]),
            &BTreeMap::new(),
        );
        assert_eq!(
            (bad.copies, bad.pages, bad.ranges),
            (1, PagesMode::All, None)
        );
    }

    #[test]
    fn paper_hints_match_by_name_or_size() {
        let by_pwg = PaperHint {
            pwg: Some("na_letter".into()),
            ..PaperHint::default()
        };
        assert!(by_pwg.resembles(&Media::from_value("Letter")));
        assert!(!by_pwg.resembles(&a4()));
        let by_ppd = PaperHint {
            ppd: Some("a4".into()),
            ..PaperHint::default()
        };
        assert_eq!(by_ppd.position(&[a4()]), Some(0));
        // Either variant can be picked, in whichever order the printer lists them.
        let list = [a4(), Media::from_value("A4.Borderless")];
        for (i, media) in list.iter().enumerate() {
            let hint = PaperHint {
                ppd: Some(media.value.clone()),
                pwg: Some(media.pwg.clone()),
                size: media.size,
            };
            assert_eq!(hint.position(&list), Some(i));
        }
        let by_size = PaperHint {
            size: Some((210.2, 296.5)),
            ..PaperHint::default()
        };
        assert!(by_size.resembles(&Media::from_value("iso_a4_210x297mm")));
    }

    #[test]
    fn orientation_switch_keeps_reversed_variants() {
        assert_eq!(
            Orientation::Portrait.with_landscape(true),
            Orientation::Landscape
        );
        assert_eq!(
            Orientation::ReverseLandscape.with_landscape(true),
            Orientation::ReverseLandscape
        );
        assert_eq!(
            Orientation::ReverseLandscape.with_landscape(false),
            Orientation::Portrait
        );
        assert_eq!(
            Orientation::parse("reverse-portrait"),
            Some(Orientation::ReversePortrait)
        );
    }
}
