//! Colour roles, interface font and text size, kept in a GPUI global and following the
//! desktop: the Settings portal's `color-scheme`, `accent-color` and `contrast`, and the
//! interface font and text scaling GNOME-style settings name.
//!
//! The dialogs look like skwir's (<https://github.com/skwir-org/skwir>, Apache-2.0, as is
//! this crate's alternative licence): its own palette (`crates/ui/src/palettes.rs`, the
//! "skwir" palette) wearing the desktop's accent, every other colour derived from it in
//! Oklab and its contrast guarded exactly as skwir's `theme.rs` and `color.rs` do (ADR-071,
//! "The desktop's colors and font, Skwir's own controls"). The derivation, the steps and the
//! guards below are ported from there.
//!
//! Role mapping, skwir token to ours (a dialog is a skwir modal panel: the panel stands on
//! skwir's `surface`, the controls and lists in it on skwir's `bg`):
//!
//! | skwir | here |
//! |---|---|
//! | `surface` (panel) | [`Theme::bg`] |
//! | `bg` (fields, list boxes, buttons) | [`Theme::surface`] |
//! | `hover` | [`Theme::surface_2`] |
//! | `text` / `text_muted` | [`Theme::fg`] (and `fg_2`) / [`Theme::muted`] |
//! | `border` | [`Theme::border`] |
//! | `accent` / `on_accent` / `accent_text` | [`Theme::accent`] / `accent_fg` / `accent_text` |
//! | `selection_bg` / `selection_text` | [`Theme::selection_bg`] / `selection_fg` |
//! | `error`, `warning`, `success` | the same names |

use futures::StreamExt;
use gpui::{App, Global, Rgba, SharedString, WindowAppearance, rgb};
use zbus::{Connection, OwnedVariant, Proxy};

use crate::bridge::Ui;

/// Oklab colour maths and the contrast guards, ported from skwir's `crates/ui/src/color.rs`
/// (Apache-2.0), which works on `Hsla`; here on the sRGB `Rgba` the rest of this crate uses.
mod color {
    use gpui::Rgba;

    pub const WHITE: Rgba = Rgba {
        r: 1.0,
        g: 1.0,
        b: 1.0,
        a: 1.0,
    };
    pub const BLACK: Rgba = Rgba {
        r: 0.0,
        g: 0.0,
        b: 0.0,
        a: 1.0,
    };

    fn rgba(r: f32, g: f32, b: f32, a: f32) -> Rgba {
        Rgba { r, g, b, a }
    }

    /// An sRGB channel (0 to 1) in linear light.
    pub fn linear(c: f32) -> f32 {
        if c <= 0.040_45 {
            c / 12.92
        } else {
            ((c + 0.055) / 1.055).powf(2.4)
        }
    }

    /// A linear channel (0 to 1) as sRGB stores it.
    fn encoded(c: f32) -> f32 {
        if c <= 0.003_130_8 {
            c * 12.92
        } else {
            1.055 * c.powf(1. / 2.4) - 0.055
        }
    }

    /// A colour's relative luminance, its opacity left aside.
    pub fn luminance(c: Rgba) -> f32 {
        0.2126 * linear(c.r) + 0.7152 * linear(c.g) + 0.0722 * linear(c.b)
    }

    /// The contrast of two relative luminances, from 1 to 21.
    pub fn contrast(a: f32, b: f32) -> f32 {
        (a.max(b) + 0.05) / (a.min(b) + 0.05)
    }

    /// Whether `fg` reads at `ratio` on each of `grounds`.
    pub fn reads(fg: Rgba, grounds: &[Rgba], ratio: f32) -> bool {
        let y = luminance(fg);
        grounds.iter().all(|g| contrast(y, luminance(*g)) >= ratio)
    }

    /// APCA's lightness contrast of `text` on `ground` (the W3C Silver drafts' 0.0.98G): its
    /// sign is the side the text is on. Tells which side an ink goes to, never whether it
    /// reads.
    fn lightness_contrast(text: Rgba, ground: Rgba) -> f32 {
        let y = |c: Rgba| {
            let y = 0.212_672_9 * c.r.clamp(0., 1.).powf(2.4)
                + 0.715_152_2 * c.g.clamp(0., 1.).powf(2.4)
                + 0.072_175 * c.b.clamp(0., 1.).powf(2.4);
            if y < 0.022 {
                y + (0.022 - y).powf(1.414)
            } else {
                y
            }
        };
        let (text, ground) = (y(text), y(ground));
        if (ground - text).abs() < 0.0005 {
            return 0.;
        }
        let contrast = if ground > text {
            let s = (ground.powf(0.56) - text.powf(0.57)) * 1.14;
            if s < 0.1 { 0. } else { s - 0.027 }
        } else {
            let s = (ground.powf(0.65) - text.powf(0.62)) * 1.14;
            if s > -0.1 { 0. } else { s + 0.027 }
        };
        contrast * 100.
    }

    /// The ink to draw on `fill`, of `light` and `dark`: the one that reads there at `ratio`
    /// when only one does, else the one that stands out more to the eye.
    pub fn ink_on(fill: Rgba, light: Rgba, dark: Rgba, ratio: f32) -> Rgba {
        match (reads(light, &[fill], ratio), reads(dark, &[fill], ratio)) {
            (true, false) => light,
            (false, true) => dark,
            _ => {
                if lightness_contrast(light, fill).abs() >= lightness_contrast(dark, fill).abs() {
                    light
                } else {
                    dark
                }
            }
        }
    }

    /// A colour in Oklab (Björn Ottosson's): `l` its lightness, `a` and `b` hue and chroma.
    #[derive(Clone, Copy)]
    pub struct Oklab {
        pub l: f32,
        pub a: f32,
        pub b: f32,
    }

    /// Chroma under this is a gray's rounding, not a hue.
    const GRAY: f32 = 1e-4;

    impl Oklab {
        pub fn of(c: Rgba) -> Self {
            let [r, g, b] = [c.r, c.g, c.b].map(linear);
            let l = 0.412_221_46 * r + 0.536_332_55 * g + 0.051_445_99 * b;
            let m = 0.211_903_5 * r + 0.680_699_5 * g + 0.107_396_96 * b;
            let s = 0.088_302_46 * r + 0.281_718_85 * g + 0.629_978_7 * b;
            let [l, m, s] = [l, m, s].map(f32::cbrt);
            let lab = Oklab {
                l: 0.210_454_26 * l + 0.793_617_8 * m - 0.004_072_047 * s,
                a: 1.977_998_5 * l - 2.428_592_2 * m + 0.450_593_7 * s,
                b: 0.025_904_037 * l + 0.782_771_77 * m - 0.808_675_77 * s,
            };
            if lab.a.hypot(lab.b) < GRAY {
                Oklab {
                    a: 0.,
                    b: 0.,
                    ..lab
                }
            } else {
                lab
            }
        }

        /// The way from `self` (0) to `other` (1), `along` of it; past either end beyond it.
        pub fn mix(self, other: Oklab, along: f32) -> Oklab {
            Oklab {
                l: self.l + (other.l - self.l) * along,
                a: self.a + (other.a - self.a) * along,
                b: self.b + (other.b - self.b) * along,
            }
        }

        /// The colour at this lightness and hue with opacity `alpha`: its chroma lessened
        /// until sRGB has it.
        pub fn to_rgba(self, alpha: f32) -> Rgba {
            let l = self.l.clamp(0., 1.);
            let at = |share: f32| linear_rgb(l, self.a * share, self.b * share);
            let mut rgb = at(1.);
            if !in_gamut(rgb) {
                let (mut inside, mut outside) = (0f32, 1f32);
                for _ in 0..20 {
                    let share = f32::midpoint(inside, outside);
                    if in_gamut(at(share)) {
                        inside = share;
                    } else {
                        outside = share;
                    }
                }
                rgb = at(inside);
            }
            let [r, g, b] = rgb.map(|c| encoded(c.clamp(0., 1.)));
            rgba(r, g, b, alpha)
        }
    }

    fn linear_rgb(l: f32, a: f32, b: f32) -> [f32; 3] {
        let lms = [
            l + 0.396_337_78 * a + 0.215_803_76 * b,
            l - 0.105_561_346 * a - 0.063_854_17 * b,
            l - 0.089_484_18 * a - 1.291_485_5 * b,
        ]
        .map(|c| c * c * c);
        [
            4.076_741_7 * lms[0] - 3.307_711_6 * lms[1] + 0.230_969_94 * lms[2],
            -1.268_438 * lms[0] + 2.609_757_4 * lms[1] - 0.341_319_38 * lms[2],
            -0.004_196_086_3 * lms[0] - 0.703_418_6 * lms[1] + 1.707_614_7 * lms[2],
        ]
    }

    fn in_gamut(rgb: [f32; 3]) -> bool {
        rgb.iter().all(|c| (-1e-5..=1. + 1e-5).contains(c))
    }

    /// `lab`'s hue at the lightness whose luminance is `target`: the lightest at or under it,
    /// or (`over`) the darkest at or over it.
    fn at_luminance(lab: Oklab, alpha: f32, target: f32, over: bool) -> Rgba {
        let at = |l: f32| Oklab { l, ..lab }.to_rgba(alpha);
        let (mut dark, mut light) = (0f32, 1f32);
        for _ in 0..24 {
            let l = f32::midpoint(dark, light);
            if luminance(at(l)) < target {
                dark = l;
            } else {
                light = l;
            }
        }
        at(if over { light } else { dark })
    }

    /// `fg` made to read at `ratio` on each of `grounds`: itself when it does, else its hue
    /// at the lightness nearest its own that does, else black or white, whichever reads
    /// better.
    pub fn readable(fg: Rgba, grounds: &[Rgba], ratio: f32) -> Rgba {
        if reads(fg, grounds, ratio) {
            return fg;
        }
        // Aim a little past the ratio, so rounding back to a colour keeps it.
        let aim = ratio * 1.002;
        let lab = Oklab::of(fg);
        let ys = || grounds.iter().map(|g| luminance(*g));
        let under = ys().map(|y| (y + 0.05) / aim - 0.05).fold(1., f32::min);
        let over = ys().map(|y| (y + 0.05) * aim - 0.05).fold(0., f32::max);
        let darker = (under >= 0.).then(|| at_luminance(lab, fg.a, under, false));
        let lighter = (over <= 1.).then(|| at_luminance(lab, fg.a, over, true));
        let nearest = [darker, lighter]
            .into_iter()
            .flatten()
            .filter(|c| reads(*c, grounds, ratio))
            .min_by(|x, y| {
                let far = |c: &Rgba| (Oklab::of(*c).l - lab.l).abs();
                far(x).total_cmp(&far(y))
            });
        nearest.unwrap_or_else(|| {
            let worst = |c: Rgba| {
                let y = luminance(c);
                ys().map(|g| contrast(y, g)).fold(21., f32::min)
            };
            let (black, white) = (BLACK.opacity(fg.a), WHITE.opacity(fg.a));
            if worst(black) >= worst(white) {
                black
            } else {
                white
            }
        })
    }

    /// `fg` made to read at `ratio` on the fill `ground`, and the fill: `fg` kept on its side
    /// of the fill and moved in lightness as little as reads; when even that side's end
    /// falls short, `fg` is that end and the fill moves away from it until it reads.
    pub fn readable_on(fg: Rgba, ground: Rgba, ratio: f32) -> (Rgba, Rgba) {
        if reads(fg, &[ground], ratio) {
            return (fg, ground);
        }
        let (y, under) = (luminance(fg), luminance(ground));
        let lighter = if (y - under).abs() > f32::EPSILON {
            y > under
        } else {
            ink_on(ground, WHITE, BLACK, ratio) == WHITE
        };
        let aim = ratio * 1.002;
        let lab = Oklab::of(fg);
        let moved = if lighter {
            let over = (under + 0.05) * aim - 0.05;
            (over <= 1.).then(|| at_luminance(lab, fg.a, over, true))
        } else {
            let below = (under + 0.05) / aim - 0.05;
            (below >= 0.).then(|| at_luminance(lab, fg.a, below, false))
        };
        if let Some(fg) = moved.filter(|fg| reads(*fg, &[ground], ratio)) {
            return (fg, ground);
        }
        let end = if lighter { WHITE } else { BLACK }.opacity(fg.a);
        (end, readable(ground, &[end], ratio))
    }

    /// The colour nearest `from` on the way to `to` (in Oklab) of which `holds`: `holds`
    /// turns once along the way and holds at `to`, which is the answer where nothing nearer
    /// holds.
    pub fn nearest(from: Rgba, to: Rgba, holds: impl Fn(Rgba) -> bool) -> Rgba {
        let (a, b) = (Oklab::of(from), Oklab::of(to));
        let at = |share: f32| a.mix(b, share).to_rgba(from.a);
        let (mut near, mut far) = (0f32, 1f32);
        for _ in 0..32 {
            let share = f32::midpoint(near, far);
            if holds(at(share)) {
                far = share;
            } else {
                near = share;
            }
        }
        if far < 1. { at(far) } else { to }
    }

    /// The translucent colour that, laid over `ground`, shows `seen`: the way from one to
    /// the other carried on to the edge of sRGB, at the opacity that comes back to `seen`.
    /// Laid over another ground it makes the same change there, so a hover reads on the panel
    /// as on the lists in it.
    pub fn overlay(ground: Rgba, seen: Rgba) -> Rgba {
        let from = [ground.r, ground.g, ground.b];
        let way = [seen.r - from[0], seen.g - from[1], seen.b - from[2]];
        // How many times the way fits before a channel leaves 0 to 1.
        let reach = from
            .iter()
            .zip(way)
            .filter(|(_, d)| d.abs() > 1e-4)
            .map(|(c, d)| if d > 0. { (1. - c) / d } else { -c / d })
            .fold(f32::INFINITY, f32::min);
        if !reach.is_finite() {
            return seen.opacity(0.);
        }
        if reach <= 1. {
            return seen;
        }
        let [r, g, b] = [0, 1, 2].map(|i| (from[i] + way[i] * reach).clamp(0., 1.));
        rgba(r, g, b, 1. / reach)
    }
}

use color::Oklab;

/// How far the chrome (`surface`) stands from what is read (`bg`) at least (skwir's
/// `theme::CHROME`).
const CHROME: f32 = 1.08;

/// Where a derived colour lies, in Oklab: `along` the way from `bg` (0) to `text` (1), its
/// hue moved `tint` of the way to the accent's (skwir's `theme::Step`).
#[derive(Clone, Copy)]
struct Step {
    along: f32,
    tint: f32,
}

impl Step {
    const fn new(along: f32, tint: f32) -> Self {
        Step { along, tint }
    }

    fn of(self, bg: Oklab, text: Oklab, accent: Oklab) -> Rgba {
        let at = bg.mix(text, self.along);
        Oklab {
            l: at.l,
            a: at.a + (accent.a - at.a) * self.tint,
            b: at.b + (accent.b - at.b) * self.tint,
        }
        .to_rgba(1.)
    }
}

/// A look's steps (skwir's `theme::LIGHT` and `DARK`).
struct Steps {
    zebra: Step,
    code_bg: Step,
    hover: Step,
    border: Step,
    text_muted: Step,
    selection_bg: Step,
    selection_text: Step,
}

const LIGHT: Steps = Steps {
    zebra: Step::new(0.021, 0.01),
    code_bg: Step::new(0.036, 0.015),
    hover: Step::new(0.05, 0.065),
    border: Step::new(0.138, 0.),
    text_muted: Step::new(0.59, 0.),
    selection_bg: Step::new(0.092, 0.2),
    selection_text: Step::new(0.906, 0.6),
};

const DARK: Steps = Steps {
    zebra: Step::new(0.031, 0.),
    code_bg: Step::new(0.078, 0.057),
    hover: Step::new(0.105, 0.114),
    border: Step::new(0.164, 0.),
    text_muted: Step::new(0.654, 0.),
    selection_bg: Step::new(0.286, 0.76),
    selection_text: Step::new(1.11, 0.),
};

/// The colours a look is made of: skwir's own palette (`palettes::SKWIR`), whose accent the
/// desktop's replaces.
struct Base {
    dark: bool,
    bg: Rgba,
    surface: Rgba,
    text: Rgba,
    accent: Rgba,
    error: Rgba,
    warning: Rgba,
    success: Rgba,
}

impl Base {
    fn own(dark: bool) -> Self {
        if dark {
            Self {
                dark,
                bg: rgb(0x1e1e1e),
                surface: rgb(0x262626),
                text: rgb(0xe6e6e6),
                accent: rgb(0x6ea8fe),
                error: rgb(0xff6b6b),
                warning: rgb(0xf2b84b),
                success: rgb(0x6fcf7f),
            }
        } else {
            Self {
                dark,
                bg: rgb(0xfafafa),
                surface: rgb(0xf0f0f0),
                text: rgb(0x1f1f1f),
                accent: rgb(0x2f6feb),
                error: rgb(0xc62828),
                warning: rgb(0xb26a00),
                success: rgb(0x2e7d32),
            }
        }
    }
}

/// `fg` made to read on `grounds` at `ratio` (skwir's `theme::guarded`).
fn guarded(name: &str, fg: Rgba, grounds: &[Rgba], ratio: f32) -> Rgba {
    let fg = color::readable(fg, grounds, ratio);
    if !color::reads(fg, grounds, ratio) {
        log::debug!("theme: {name} cannot read at {ratio}:1 on all its grounds");
    }
    fg
}

/// The ink on a fill that is also a mark on `grounds` (the accent: a focus ring, a switch
/// that is on), and the fill: the ink kept on its side, the fill giving way no further than
/// it still stands out on `grounds` at `mark` (skwir's `theme::on_mark`).
fn on_mark(ink: Rgba, fill: Rgba, grounds: &[Rgba], text: f32, mark: f32) -> (Rgba, Rgba) {
    let (on, moved) = color::readable_on(ink, fill, text);
    if moved == fill || color::reads(moved, grounds, mark) || !color::reads(fill, grounds, mark) {
        return (on, moved);
    }
    let marked = color::nearest(moved, fill, |fill| color::reads(fill, grounds, mark));
    if color::reads(on, &[marked], text) {
        return (on, marked);
    }
    let on = color::readable(ink, &[fill], text);
    if color::reads(on, &[fill], text) {
        (on, fill)
    } else {
        (on, color::readable(fill, &[on], text))
    }
}

/// The interface font families tried in order, as skwir's `fonts::INTERFACE` does: Inter
/// first, then the usual system sans fonts.
const INTERFACE_FONTS: &[&str] = &[
    "Inter",
    "DejaVu Sans",
    "Noto Sans",
    "Liberation Sans",
    "Cantarell",
];

/// GTK's own 10 pt, as skwir's `sizes::SYSTEM_BODY` on Linux: the body text size in pixels
/// where the desktop names none.
const SYSTEM_BODY: f32 = 10. * 96. / 72.;

/// The share of a rem that is body text: gpui's `text_sm`, skwir's `sizes::BODY_REMS`.
const BODY_REMS: f32 = 0.875;

#[derive(Clone, Copy, Debug)]
#[allow(dead_code)] // the whole palette is offered to every dialog
pub struct Theme {
    pub dark: bool,
    /// The dialog's own ground (skwir's panel, its `surface`).
    pub bg: Rgba,
    /// Fields, list boxes and buttons in a dialog (skwir's `bg`).
    pub surface: Rgba,
    /// Laid over whatever is under the pointer (skwir's `hover`): translucent.
    pub surface_2: Rgba,
    pub fg: Rgba,
    pub fg_2: Rgba,
    pub muted: Rgba,
    pub border: Rgba,
    /// Marks and fills: a switch that is on, a checked box, the default button's edge.
    pub accent: Rgba,
    /// Text on an `accent` fill.
    pub accent_fg: Rgba,
    /// The accent written as text (a link): reads as text does.
    pub accent_text: Rgba,
    /// The accent as a faint wash behind text drawn in `fg`.
    pub accent_tint: Rgba,
    /// What is chosen (a selected row) and the text on it.
    pub selection_bg: Rgba,
    pub selection_fg: Rgba,
    /// `muted` text that still reads on `selection_bg`.
    pub selection_muted: Rgba,
    pub success: Rgba,
    pub warning: Rgba,
    pub error: Rgba,
    /// Body text size in pixels: the desktop's interface font size times its scaling.
    pub body: f32,
}

impl Global for Theme {}

impl Theme {
    /// The scheme with the desktop's `accent` for marks and fills, more contrast where
    /// asked, at the desktop's text size.
    fn with(dark: bool, appearance: &Appearance) -> Self {
        Self::derive(
            &Base::own(dark),
            appearance.accent,
            appearance.more_contrast,
            appearance.body(),
        )
    }

    /// Every token of the look `base` makes, its contrast guarded: skwir's `Theme::derive`
    /// cut to the tokens a dialog draws with.
    fn derive(base: &Base, accent: Option<Rgba>, more: bool, body: f32) -> Self {
        let (text_ratio, mark_ratio) = if more { (7., 4.5) } else { (4.5, 3.) };
        let steps = if base.dark { &DARK } else { &LIGHT };
        let bg = base.bg;
        // The chrome stands apart from what is read, at least as far as a notes app's sidebar
        // from its page.
        let surface = color::readable(base.surface, &[bg], CHROME);
        let accent = guarded(
            "accent",
            accent.unwrap_or(base.accent),
            &[bg, surface],
            mark_ratio,
        );
        let darkest = if color::luminance(base.text) < color::luminance(bg) {
            base.text
        } else {
            bg
        };
        let (on_accent, accent) = on_mark(
            color::ink_on(accent, color::WHITE, darkest, text_ratio),
            accent,
            &[bg, surface],
            text_ratio,
            mark_ratio,
        );

        let (from, to, hue) = (Oklab::of(bg), Oklab::of(base.text), Oklab::of(accent));
        let step = |step: Step| step.of(from, to, hue);
        let zebra = step(steps.zebra);
        let code_bg = step(steps.code_bg);
        let hover = color::overlay(bg, step(steps.hover));
        let border = step(steps.border);
        let border = if more {
            guarded("border", border, &[bg, surface], 3.)
        } else {
            border
        };
        let (ink, ground) = (step(steps.selection_text), step(steps.selection_bg));
        let (selection_fg, selection_bg) = color::readable_on(ink, ground, text_ratio);
        let grounds = [
            bg,
            surface,
            code_bg,
            zebra,
            bg.blend(hover),
            surface.blend(hover),
        ];
        let text = guarded("text", base.text, &grounds, text_ratio);
        let muted = guarded("text_muted", step(steps.text_muted), &grounds, text_ratio);
        let term = accent.opacity(0.18);
        let accent_text = guarded(
            "accent_text",
            accent,
            &[grounds.as_slice(), &[bg.blend(term), surface.blend(term)]].concat(),
            text_ratio,
        );
        let outcome = |name, c| guarded(name, c, &[bg, surface], text_ratio);

        Theme {
            dark: base.dark,
            // A dialog is a panel (skwir's `surface`) holding controls on skwir's `bg`.
            bg: surface,
            surface: bg,
            surface_2: hover,
            fg: text,
            fg_2: text,
            muted,
            border,
            accent,
            accent_fg: on_accent,
            accent_text,
            accent_tint: term,
            selection_bg,
            selection_fg,
            selection_muted: color::readable(muted, &[selection_bg], text_ratio),
            success: outcome("success", base.success),
            warning: outcome("warning", base.warning),
            error: outcome("error", base.error),
            body,
        }
    }

    pub fn get(cx: &App) -> Self {
        *cx.global::<Theme>()
    }

    /// The window's rem in pixels, so gpui's `text_sm` is the body text and every length
    /// written in rems follows the desktop's text size (skwir's `Sizes::rem`).
    pub fn rem(&self) -> f32 {
        self.body / BODY_REMS
    }
}

/// What the Settings portal said last.
#[derive(Clone, Default)]
struct Appearance {
    /// `color-scheme`: 0 no preference, 1 dark, 2 light.
    scheme: u32,
    accent: Option<Rgba>,
    /// `contrast`: the desktop asks for more.
    more_contrast: bool,
    /// The desktop's interface font family and size in pixels (`font-name`).
    font: Option<(String, f32)>,
    /// `text-scaling-factor`.
    scaling: Option<f32>,
}

impl Appearance {
    /// Body text in pixels (skwir's `sizes::hundreds`): the desktop's interface font size,
    /// else GTK's 10 pt, times its text scaling, sizes no one would read at left.
    fn body(&self) -> f32 {
        let scaling = self
            .scaling
            .filter(|f| (0.5..=4.).contains(f))
            .unwrap_or(1.);
        let size = self
            .font
            .as_ref()
            .map(|(_, px)| *px)
            .filter(|px| (6.0..=48.).contains(px))
            .unwrap_or(SYSTEM_BODY);
        size * scaling
    }
}

impl Global for Appearance {}

/// The interface family in use, kept beside the theme so [`Theme`] stays `Copy`.
static FONT: std::sync::LazyLock<std::sync::RwLock<SharedString>> =
    std::sync::LazyLock::new(|| std::sync::RwLock::new(INTERFACE_FONTS[0].into()));

/// Picks the interface family that loads: the desktop's, else the first of
/// [`INTERFACE_FONTS`] that does (skwir's `fonts::choose`, "always an explicit family").
fn choose_font(cx: &App, desktop: Option<&str>) {
    let installed = cx.text_system().all_font_names();
    let loads = |family: &str| installed.iter().any(|name| name == family);
    let chosen = desktop
        .filter(|f| loads(f))
        .or_else(|| INTERFACE_FONTS.iter().copied().find(|f| loads(f)))
        .unwrap_or(INTERFACE_FONTS[0]);
    log::debug!("interface font: {chosen}");
    *FONT
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = chosen.to_owned().into();
}

/// Sets the theme from the platform's appearance until the Settings portal answers.
pub fn init(cx: &mut App) {
    let dark = matches!(
        cx.window_appearance(),
        WindowAppearance::Dark | WindowAppearance::VibrantDark
    );
    let appearance = Appearance::default();
    choose_font(cx, None);
    cx.set_global(Theme::with(dark, &appearance));
    cx.set_global(appearance);
}

fn apply(update: impl FnOnce(&mut Appearance) + Send + 'static, ui: &Ui) {
    ui.run(move |cx| {
        let mut appearance = cx.global::<Appearance>().clone();
        update(&mut appearance);
        let dark = match appearance.scheme {
            1 => true,
            2 => false,
            _ => cx.global::<Theme>().dark,
        };
        choose_font(cx, appearance.font.as_ref().map(|(f, _)| f.as_str()));
        cx.set_global(Theme::with(dark, &appearance));
        cx.set_global(appearance);
        cx.refresh_windows();
    });
}

const APPEARANCE: &str = "org.freedesktop.appearance";
const INTERFACE: &str = "org.gnome.desktop.interface";

fn number(value: &OwnedVariant) -> Option<u32> {
    u32::try_from(value).ok()
}

/// `(ddd)` with every channel in `[0, 1]`; anything else means "no accent".
fn accent(value: &OwnedVariant) -> Option<Rgba> {
    let (r, g, b) = <(f64, f64, f64)>::try_from(value.try_clone().ok()?).ok()?;
    [r, g, b]
        .iter()
        .all(|c| (0.0..=1.0).contains(c))
        .then_some(Rgba {
            r: r as f32,
            g: g as f32,
            b: b as f32,
            a: 1.0,
        })
}

fn text_of(value: &OwnedVariant) -> Option<String> {
    String::try_from(value.try_clone().ok()?).ok()
}

fn float(value: &OwnedVariant) -> Option<f32> {
    f64::try_from(value.try_clone().ok()?)
        .ok()
        .map(|f| f as f32)
}

/// A GTK font name (`Cantarell 11`, `Inter Semi-Bold 10`) as the family and its size in
/// pixels (points at 96 dpi); a name without a size has none.
fn parse_font(name: &str) -> Option<(String, f32)> {
    const STYLES: &[&str] = &[
        "regular",
        "bold",
        "italic",
        "oblique",
        "light",
        "medium",
        "semi-bold",
        "semibold",
        "extra-bold",
        "heavy",
        "thin",
        "book",
        "condensed",
        "semi-condensed",
        "demi-bold",
    ];
    let mut words: Vec<&str> = name.split_whitespace().collect();
    let size = words.pop()?.parse::<f32>().ok().filter(|pt| *pt > 0.)?;
    while words.len() > 1
        && words
            .last()
            .is_some_and(|w| STYLES.contains(&w.to_lowercase().as_str()))
    {
        words.pop();
    }
    (!words.is_empty()).then(|| (words.join(" "), size * 96. / 72.))
}

/// Reads the appearance from the Settings portal and follows its changes. A desktop without
/// the Settings portal keeps the platform's appearance.
pub fn follow_portal_settings(connection: Connection, ui: Ui) {
    std::thread::spawn(move || {
        futures::executor::block_on(async {
            if let Err(e) = follow(&connection, &ui).await {
                log::info!("no Settings portal, keeping the platform appearance: {e}");
            }
        })
    });
}

async fn follow(connection: &Connection, ui: &Ui) -> zbus::Result<()> {
    let settings = Proxy::new(
        connection,
        "org.freedesktop.portal.Desktop",
        "/org/freedesktop/portal/desktop",
        "org.freedesktop.portal.Settings",
    )
    .await?;
    let mut changes = settings.receive_signal("SettingChanged").await?;
    let read = async |namespace: &str, key: &str| -> Option<OwnedVariant> {
        let reply = settings
            .call_method("ReadOne", &(namespace, key))
            .await
            .ok()?;
        reply.body().deserialize::<OwnedVariant>().ok()
    };
    let scheme = read(APPEARANCE, "color-scheme")
        .await
        .as_ref()
        .and_then(number);
    let accent_color = read(APPEARANCE, "accent-color")
        .await
        .as_ref()
        .and_then(accent);
    let contrast = read(APPEARANCE, "contrast").await.as_ref().and_then(number);
    let font = read(INTERFACE, "font-name")
        .await
        .as_ref()
        .and_then(text_of)
        .and_then(|name| parse_font(&name));
    let scaling = read(INTERFACE, "text-scaling-factor")
        .await
        .as_ref()
        .and_then(float);
    apply(
        move |a| {
            a.scheme = scheme.unwrap_or(0);
            a.accent = accent_color;
            a.more_contrast = contrast == Some(1);
            a.font = font;
            a.scaling = scaling;
        },
        ui,
    );
    while let Some(message) = changes.next().await {
        let Ok((namespace, key, value)) = message
            .body()
            .deserialize::<(String, String, OwnedVariant)>()
        else {
            continue;
        };
        match (namespace.as_str(), key.as_str()) {
            (APPEARANCE, "color-scheme") => {
                let s = number(&value).unwrap_or(0);
                apply(move |a| a.scheme = s, ui);
            }
            (APPEARANCE, "accent-color") => {
                let c = accent(&value);
                apply(move |a| a.accent = c, ui);
            }
            (APPEARANCE, "contrast") => {
                let more = number(&value) == Some(1);
                apply(move |a| a.more_contrast = more, ui);
            }
            (INTERFACE, "font-name") => {
                let font = text_of(&value).and_then(|name| parse_font(&name));
                apply(move |a| a.font = font, ui);
            }
            (INTERFACE, "text-scaling-factor") => {
                let scaling = float(&value);
                apply(move |a| a.scaling = scaling, ui);
            }
            _ => {}
        }
    }
    Ok(())
}

impl Theme {
    /// The interface font family: the desktop's, else the first of skwir's candidates that
    /// loads.
    pub fn font_family(&self) -> SharedString {
        FONT.read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    impl Theme {
        fn dark() -> Self {
            Self::derive(&Base::own(true), None, false, SYSTEM_BODY)
        }

        fn light() -> Self {
            Self::derive(&Base::own(false), None, false, SYSTEM_BODY)
        }
    }

    #[test]
    fn font_names_split_into_family_and_pixels() {
        assert_eq!(
            parse_font("Cantarell 11"),
            Some(("Cantarell".into(), 11. * 96. / 72.))
        );
        assert_eq!(
            parse_font("Inter Semi-Bold 10"),
            Some(("Inter".into(), 10. * 96. / 72.))
        );
        assert_eq!(
            parse_font("DejaVu Sans 10"),
            Some(("DejaVu Sans".into(), 10. * 96. / 72.))
        );
        assert_eq!(parse_font("Cantarell"), None);
    }

    #[test]
    fn text_reads_on_every_ground_in_both_looks() {
        for theme in [Theme::light(), Theme::dark()] {
            for (fg, ground) in [
                (theme.fg, theme.bg),
                (theme.fg, theme.surface),
                (theme.muted, theme.bg),
                (theme.muted, theme.surface),
                (theme.selection_fg, theme.selection_bg),
                (theme.accent_fg, theme.accent),
            ] {
                assert!(color::reads(fg, &[ground], 4.5), "dark={}", theme.dark);
            }
        }
    }
}
