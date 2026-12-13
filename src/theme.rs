//! Colour roles, interface font and text size, kept in a GPUI global and following the
//! desktop: the Settings portal's `color-scheme`, `accent-color` and `contrast`, Mandara's
//! palette, and the interface font and text scaling GNOME-style settings name.
//!
//! The dialogs wear the look of the Zed editor's interface (<https://zed.dev>): One Dark and
//! One Light, flat surfaces told apart by a step of lightness, 1 px borders, small radii,
//! translucent accent washes for the emphasised controls and a compact 14 px type scale. The
//! values are Zed's design values, written down here from its default theme
//! (`assets/themes/one/one.json`) and its UI kit (`crates/ui`: `styles/elevation.rs`,
//! `components/button`, `list`, `toggle`, `modal`; `crates/ui_input`; `crates/picker`); none of
//! its code is used.
//!
//! Zed role mapping, Zed's token to ours (a dialog is a Zed modal: the panel stands on the
//! elevated surface, the fields and lists in it on the editor ground):
//!
//! | Zed | here |
//! |---|---|
//! | `elevated_surface.background` (the modal) | [`Theme::bg`] |
//! | `editor.background` (fields, list boxes) | [`Theme::surface`] |
//! | `element.background` (a button's face) | [`Theme::element`] |
//! | `ghost_element.hover` / `.active`, `ghost_element.selected` | [`Theme::hover`] / [`Theme::active`] |
//! | `text`, `text.muted`, `text.placeholder` (also `text.disabled`) | [`Theme::fg`], [`Theme::muted`], [`Theme::placeholder`] |
//! | `border`, `border.variant`, `border.focused` | [`Theme::border`], [`Theme::border_variant`], [`Theme::border_focused`] |
//! | `text.accent`, `info` (and its `.background`, `.border`) | [`Theme::accent_text`], [`Theme::accent`] (`accent_tint`, `accent_border`) |
//! | `error`, `warning`, `success` (and their `.background`, `.border`) | the same names, `_bg` and `_border` |
//! | the player's selection | [`Theme::text_selection`] |
//!
//! The desktop's accent replaces One's blue and every role that depends on it is derived from
//! it. While Mandara's palette (`io.github.m0rf30.Palette`, published by this portal's own
//! Settings namespace and read like the appearance) is there and agrees with the colour
//! scheme, the surfaces, text, border and status colours come from it instead of One's, put
//! on the same roles with the lightness steps One itself uses. `contrast` asks for the
//! stronger text and borders of the guards below.
//!
//! The colour maths (Oklab) and the contrast guards, [`guarded`], [`CHROME`] and the text
//! size rules ([`SYSTEM_BODY`], [`BODY_REMS`], [`Appearance::body`]) are ported from skwir
//! (<https://github.com/skwir-org/skwir>, Apache-2.0, as is this crate's alternative
//! licence): its `crates/ui/src/color.rs`, `theme.rs` and `sizes.rs`.

use std::collections::HashMap;

use futures::{
    StreamExt,
    future::{Either, select},
};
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
}

use color::Oklab;

/// How far the field ground stands from the panel at least, as contrast (skwir's
/// `theme::CHROME`): lists and fields never melt into the dialog they are in.
const CHROME: f32 = 1.08;

/// Where a surface or a text colour of the Zed look lies between the panel (0) and the text
/// (1), in Oklab, as measured on One Dark and One Light, whose steps agree to within a
/// hundredth: what a Mandara palette gets in place of One's literals.
mod along {
    /// A button's face (Zed's `background`).
    pub const ELEMENT: f32 = 0.077;
    /// `ghost_element.hover` and `border.variant`.
    pub const HOVER: f32 = 0.053;
    /// `element.active` and `ghost_element.selected`.
    pub const ACTIVE: f32 = 0.148;
    /// `border`.
    pub const BORDER: f32 = 0.153;
    /// `text.muted`.
    pub const MUTED: f32 = 0.725;
    /// `text.placeholder`.
    pub const PLACEHOLDER: f32 = 0.52;
}

/// How much of the accent a text selection covers, Zed's player selection (`3d` of `ff`).
const SELECTION: f32 = 0.24;

/// The colours a look is made of before the accent and the contrast setting are applied:
/// One Dark's or One Light's, or Mandara's put on the same roles.
struct Base {
    dark: bool,
    /// `elevated_surface.background`: the dialog.
    ground: Rgba,
    /// `editor.background`: fields and lists.
    field: Rgba,
    /// `background`, what a modal's buttons stand on.
    element: Rgba,
    /// `ghost_element.hover`.
    hover: Rgba,
    /// `element.active`, `ghost_element.selected`.
    active: Rgba,
    border: Rgba,
    border_variant: Rgba,
    text: Rgba,
    muted: Rgba,
    placeholder: Rgba,
    accent: Rgba,
    success: Rgba,
    warning: Rgba,
    error: Rgba,
}

impl Base {
    /// One Dark and One Light, from `assets/themes/one/one.json`.
    fn one(dark: bool) -> Self {
        if dark {
            Self {
                dark,
                ground: rgb(0x2f343e),
                field: rgb(0x282c33),
                element: rgb(0x3b414d),
                hover: rgb(0x363c46),
                active: rgb(0x454a56),
                border: rgb(0x464b57),
                border_variant: rgb(0x363c46),
                text: rgb(0xdce0e5),
                muted: rgb(0xa9afbc),
                placeholder: rgb(0x878a98),
                accent: rgb(0x74ade8),
                success: rgb(0xa1c181),
                warning: rgb(0xdec184),
                error: rgb(0xd07277),
            }
        } else {
            Self {
                dark,
                ground: rgb(0xebebec),
                field: rgb(0xfafafa),
                element: rgb(0xdcdcdd),
                hover: rgb(0xdfdfe0),
                active: rgb(0xcacaca),
                border: rgb(0xc9c9ca),
                border_variant: rgb(0xdfdfe0),
                text: rgb(0x242529),
                muted: rgb(0x58585a),
                placeholder: rgb(0x7e8086),
                accent: rgb(0x5c78e2),
                success: rgb(0x669f59),
                warning: rgb(0xa48819),
                error: rgb(0xd36151),
            }
        }
    }

    /// Mandara's palette on Zed's roles: its card is the dialog, its window ground the
    /// fields and lists, its text the text and its border the border while that stands out
    /// from the card about as One's does; the rest follow at One's steps. The status
    /// colours are Mandara's where it has them.
    fn mandara(palette: &Palette, dark: bool) -> Self {
        let one = Self::one(dark);
        let (ground, text) = (palette.surface, palette.fg);
        let step = |share: f32| Oklab::of(ground).mix(Oklab::of(text), share).to_rgba(1.);
        let step_border = step(along::BORDER);
        let border = palette
            .border
            .map(|edge| ground.blend(edge))
            .filter(|edge| {
                let share = (Oklab::of(*edge).l - Oklab::of(ground).l)
                    / (Oklab::of(text).l - Oklab::of(ground).l);
                (0.6..=2.0).contains(&(share / along::BORDER))
            })
            .unwrap_or(step_border);
        Self {
            dark,
            ground,
            field: palette.bg,
            element: step(along::ELEMENT),
            hover: step(along::HOVER),
            active: step(along::ACTIVE),
            border,
            border_variant: step(along::HOVER),
            text,
            muted: step(along::MUTED),
            placeholder: step(along::PLACEHOLDER),
            accent: palette.accent.unwrap_or(one.accent),
            success: palette.success.unwrap_or(one.success),
            warning: palette.warning.unwrap_or(one.warning),
            error: palette.error.unwrap_or(one.error),
        }
    }
}

/// Mandara's colours as the portal publishes them in `io.github.m0rf30.Palette`.
#[derive(Clone, Debug, PartialEq)]
struct Palette {
    bg: Rgba,
    fg: Rgba,
    /// `surface`, Mandara's card: the dialog's own ground.
    surface: Rgba,
    /// Translucent where Mandara's border is.
    border: Option<Rgba>,
    accent: Option<Rgba>,
    success: Option<Rgba>,
    warning: Option<Rgba>,
    error: Option<Rgba>,
}

impl Palette {
    /// The palette the keys name (`#rrggbb` or `#rrggbbaa` strings); it needs at least `bg`
    /// and `fg`.
    fn parse(keys: &HashMap<String, String>) -> Option<Self> {
        let color = |key: &str| keys.get(key).and_then(|v| hex(v));
        let bg = color("bg")?;
        Some(Self {
            bg,
            fg: color("fg")?,
            surface: color("surface").or_else(|| color("panel")).unwrap_or(bg),
            border: color("border"),
            accent: color("accent"),
            success: color("success"),
            warning: color("warning"),
            error: color("error"),
        })
    }

    /// Whether the palette is a dark one: its ground is darker than its text.
    fn dark(&self) -> bool {
        color::luminance(self.bg) < color::luminance(self.fg)
    }
}

/// `#rrggbb` or `#rrggbbaa`.
fn hex(text: &str) -> Option<Rgba> {
    let digits = text.trim().strip_prefix('#')?;
    if !digits.is_ascii() || !matches!(digits.len(), 6 | 8) {
        return None;
    }
    let channel = |i: usize| {
        u8::from_str_radix(digits.get(i..i + 2)?, 16)
            .ok()
            .map(|c| f32::from(c) / 255.)
    };
    Some(Rgba {
        r: channel(0)?,
        g: channel(2)?,
        b: channel(4)?,
        a: if digits.len() == 8 { channel(6)? } else { 1. },
    })
}

/// `fg` made to read on `grounds` at `ratio` (skwir's `theme::guarded`).
fn guarded(name: &str, fg: Rgba, grounds: &[Rgba], ratio: f32) -> Rgba {
    let fg = color::readable(fg, grounds, ratio);
    if !color::reads(fg, grounds, ratio) {
        log::debug!("theme: {name} cannot read at {ratio}:1 on all its grounds");
    }
    fg
}

/// `ground` with `share` of the way to `toward` (in Oklab): the opaque colour of a faint
/// wash.
fn wash(ground: Rgba, toward: Rgba, share: f32) -> Rgba {
    Oklab::of(ground).mix(Oklab::of(toward), share).to_rgba(1.)
}

/// The families tried after the desktop's own font, as Zed's UI font (IBM Plex Sans) and the
/// usual system sans fonts.
const COMMON_FONTS: &[&str] = &[
    "IBM Plex Sans",
    "Inter",
    "DejaVu Sans",
    "Noto Sans",
    "Liberation Sans",
];

/// The interface font families tried in order when the desktop names none (or not an
/// installed one): what the running desktop ships first (`XDG_CURRENT_DESKTOP`: KDE's Noto
/// Sans, GNOME's Adwaita Sans and Cantarell), then [`COMMON_FONTS`].
fn font_chain(desktops: &str) -> Vec<&'static str> {
    let mut chain = Vec::new();
    for desktop in desktops.to_lowercase().split(':') {
        match desktop {
            "kde" => chain.push("Noto Sans"),
            "gnome" => chain.extend(["Adwaita Sans", "Cantarell"]),
            _ => {}
        }
    }
    chain.extend(COMMON_FONTS);
    chain
}

/// The family to draw with: the desktop's when it loads, else the first of `chain` that
/// does, else the chain's first (always an explicit family, as skwir's `fonts::choose`).
fn pick_font(desktop: Option<&str>, chain: &[&str], loads: impl Fn(&str) -> bool) -> SharedString {
    desktop
        .filter(|family| loads(family))
        .or_else(|| chain.iter().copied().find(|family| loads(family)))
        .or_else(|| chain.first().copied())
        .unwrap_or(COMMON_FONTS[0])
        .to_owned()
        .into()
}

/// GTK's own 10 pt, as skwir's `sizes::SYSTEM_BODY` on Linux: the body text size in pixels
/// where the desktop names none.
const SYSTEM_BODY: f32 = 10. * 96. / 72.;

/// The share of a rem that is body text: gpui's `text_sm`, skwir's `sizes::BODY_REMS`. Zed's
/// 14 px labels on its 16 px rem.
const BODY_REMS: f32 = 0.875;

#[derive(Clone, Copy, Debug)]
#[allow(dead_code)] // the whole palette is offered to every dialog
pub struct Theme {
    pub dark: bool,
    /// The dialog's own ground (Zed's elevated surface).
    pub bg: Rgba,
    /// Fields and list boxes in a dialog (Zed's editor ground).
    pub surface: Rgba,
    /// A button's face (Zed's `background`, what a modal's buttons stand on).
    pub element: Rgba,
    /// What is under the pointer (Zed's ghost element hover).
    pub hover: Rgba,
    /// What is pressed, and the chosen row (Zed's element active, ghost element selected).
    pub active: Rgba,
    pub fg: Rgba,
    pub muted: Rgba,
    /// Hints in empty fields and what is disabled.
    pub placeholder: Rgba,
    /// The edge of a button, a field, a list box and the dividers inside them.
    pub border_variant: Rgba,
    /// A stronger edge: a checkbox, a switch that is off, the line under a header.
    pub border: Rgba,
    /// The edge of the control that has the keyboard focus.
    pub border_focused: Rgba,
    /// Marks and fills: a switch that is on, the focus.
    pub accent: Rgba,
    /// The accent written as text (a link): reads as text does.
    pub accent_text: Rgba,
    /// The accent as a faint wash behind text drawn in `fg` (Zed's `info.background`).
    pub accent_tint: Rgba,
    /// The edge that goes with `accent_tint` (Zed's `info.border`).
    pub accent_border: Rgba,
    /// What a text selection covers; text stays `fg` on it.
    pub text_selection: Rgba,
    pub success: Rgba,
    pub success_bg: Rgba,
    pub success_border: Rgba,
    pub warning: Rgba,
    pub warning_bg: Rgba,
    pub warning_border: Rgba,
    pub error: Rgba,
    pub error_bg: Rgba,
    pub error_border: Rgba,
    /// Body text size in pixels: the desktop's interface font size times its scaling.
    pub body: f32,
}

impl Global for Theme {}

impl Theme {
    /// `fg` made to read as text on a list row in any state: the list's face, and under the
    /// hover and the chosen fill.
    pub fn in_list(&self, fg: Rgba) -> Rgba {
        let grounds = [
            self.surface,
            self.surface.blend(self.hover),
            self.surface.blend(self.active),
        ];
        color::readable(fg, &grounds, 4.5)
    }

    /// The look with the desktop's `accent` for marks, Mandara's palette where it has one
    /// that agrees with `dark`, more contrast where asked, at the desktop's text size.
    fn with(dark: bool, appearance: &Appearance) -> Self {
        let palette = appearance.palette.as_ref().filter(|p| p.dark() == dark);
        let base = palette.map_or_else(|| Base::one(dark), |p| Base::mandara(p, dark));
        let accent = appearance.accent.or_else(|| palette.and_then(|p| p.accent));
        Self::derive(&base, accent, appearance.more_contrast, appearance.body())
    }

    /// Every role of the look `base` makes, its contrast guarded.
    fn derive(base: &Base, accent: Option<Rgba>, more: bool, body: f32) -> Self {
        let (text_ratio, mark_ratio) = if more { (7., 4.5) } else { (4.5, 3.) };
        let ground = base.ground;
        // The fields stand apart from the dialog at least as far as a sidebar from its page.
        let field = color::readable(base.field, &[ground], CHROME);
        let marks = [ground, field];
        let accent = guarded("accent", accent.unwrap_or(base.accent), &marks, mark_ratio);
        let outcome = |name, c| guarded(name, c, &marks, text_ratio);
        let (success, warning, error) = (
            outcome("success", base.success),
            outcome("warning", base.warning),
            outcome("error", base.error),
        );

        // Zed washes a status over the ground at a tenth in the dark look and a fifth in the
        // light one, and edges it a little further.
        let (wash_alpha, edge_share) = if base.dark {
            (0.10, 0.18)
        } else {
            (0.20, 0.32)
        };
        let tint = |c: Rgba| c.opacity(wash_alpha);
        let edge = |c: Rgba| wash(ground, c, edge_share);

        // Everything text is drawn on: the faces, and the faces under each wash.
        let faces = [ground, field, base.element, base.hover, base.active];
        let washes = [accent, success, warning, error]
            .map(tint)
            .into_iter()
            .chain([accent.opacity(SELECTION)])
            .collect::<Vec<_>>();
        let grounds: Vec<Rgba> = faces
            .iter()
            .copied()
            .chain(
                [ground, field]
                    .iter()
                    .flat_map(|face| washes.iter().map(|wash| face.blend(*wash))),
            )
            .collect();
        let text = guarded("text", base.text, &grounds, text_ratio);
        let muted = guarded("text_muted", base.muted, &grounds, text_ratio);
        let hint = if more { 4.5 } else { 3. };
        let placeholder = guarded("text_placeholder", base.placeholder, &faces[..4], hint);
        let accent_text = guarded("accent_text", accent, &grounds, text_ratio);

        let border = if more {
            guarded("border", base.border, &marks, 3.)
        } else {
            base.border
        };
        let border_variant = if more { border } else { base.border_variant };
        let border_focused = guarded(
            "border_focused",
            wash(ground, accent, 0.45),
            &marks,
            mark_ratio,
        );

        Theme {
            dark: base.dark,
            bg: ground,
            surface: field,
            element: base.element,
            hover: base.hover,
            active: base.active,
            fg: text,
            muted,
            placeholder,
            border_variant,
            border,
            border_focused,
            accent,
            accent_text,
            accent_tint: tint(accent),
            accent_border: edge(accent),
            text_selection: accent.opacity(SELECTION),
            success,
            success_bg: tint(success),
            success_border: edge(success),
            warning,
            warning_bg: tint(warning),
            warning_border: edge(warning),
            error,
            error_bg: tint(error),
            error_border: edge(error),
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

    /// The interface font family: the desktop's, else the first of the desktop's own and the
    /// common sans fonts that loads.
    pub fn font_family(&self) -> SharedString {
        FONT.read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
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
    /// Mandara's palette, while it is published.
    palette: Option<Palette>,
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
    std::sync::LazyLock::new(|| std::sync::RwLock::new(COMMON_FONTS[0].into()));

/// Picks the interface family that loads, by [`pick_font`], and keeps it for [`Theme`].
fn choose_font(cx: &App, desktop: Option<&str>) {
    let installed = cx.text_system().all_font_names();
    let desktops = std::env::var("XDG_CURRENT_DESKTOP").unwrap_or_default();
    let chosen = pick_font(desktop, &font_chain(&desktops), |family| {
        installed.iter().any(|name| name == family)
    });
    log::debug!("interface font: {chosen}");
    *FONT
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = chosen;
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
            // No preference: the platform's own appearance, not whatever was set before.
            _ => matches!(
                cx.window_appearance(),
                WindowAppearance::Dark | WindowAppearance::VibrantDark
            ),
        };
        choose_font(cx, appearance.font.as_ref().map(|(f, _)| f.as_str()));
        cx.set_global(Theme::with(dark, &appearance));
        cx.set_global(appearance);
        cx.refresh_windows();
    });
}

/// How long the palette signals must stay quiet before the palette is read again.
const SETTLE: std::time::Duration = std::time::Duration::from_millis(75);

const APPEARANCE: &str = "org.freedesktop.appearance";
const INTERFACE: &str = "org.gnome.desktop.interface";
/// Where Mandara's colours are published (see `config::PALETTE`).
const PALETTE: &str = crate::config::PALETTE;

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

/// Mandara's palette as the portal publishes it, `None` while it publishes none.
async fn read_palette(settings: &Proxy<'_>) -> Option<Palette> {
    let reply = settings
        .call_method("ReadAll", &(vec![PALETTE],))
        .await
        .ok()?;
    let all: HashMap<String, HashMap<String, OwnedVariant>> = reply.body().deserialize().ok()?;
    let keys: HashMap<String, String> = all
        .get(PALETTE)?
        .iter()
        .filter_map(|(key, value)| Some((key.clone(), text_of(value)?)))
        .collect();
    Palette::parse(&keys)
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
    let palette = read_palette(&settings).await;
    apply(
        move |a| {
            a.scheme = scheme.unwrap_or(0);
            a.accent = accent_color;
            a.more_contrast = contrast == Some(1);
            a.font = font;
            a.scaling = scaling;
            a.palette = palette;
        },
        ui,
    );
    // Whether the palette has to be read again once the signals settle.
    let mut reread = false;
    loop {
        let message = if reread {
            match select(changes.next(), async_io::Timer::after(SETTLE)).await {
                Either::Left((message, _)) => message,
                Either::Right(_) => {
                    reread = false;
                    let palette = read_palette(&settings).await;
                    apply(move |a| a.palette = palette, ui);
                    continue;
                }
            }
        } else {
            changes.next().await
        };
        let Some(message) = message else { break };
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
        // Mandara's palette comes and goes with its colour scheme; a palette that went away
        // is announced by no signal, so the namespace is read again after the changes that
        // can go with it; a palette switch changes about fifteen keys at once, read once.
        if matches!(namespace.as_str(), PALETTE | APPEARANCE) {
            reread = true;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Mandara's dark palette, as `mandara-colors.css` published it for a wallpaper.
    fn mandara_dark() -> Palette {
        Palette::parse(&keys(&[
            ("bg", "#151218"),
            ("fg", "#e8e0e8"),
            ("surface", "#211e24"),
            ("border", "#958e9959"),
            ("accent", "#d8bafb"),
            ("success", "#00dcb6"),
            ("warning", "#ffbe7a"),
            ("error", "#ff9797"),
        ]))
        .unwrap()
    }

    fn mandara_light() -> Palette {
        Palette::parse(&keys(&[
            ("bg", "#fff8f5"),
            ("fg", "#221a15"),
            ("surface", "#f9ece5"),
            ("accent", "#8f4d2a"),
        ]))
        .unwrap()
    }

    fn keys(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect()
    }

    /// Every look the theme can be asked for: One and Mandara, light and dark, with and
    /// without a desktop accent, with and without more contrast.
    fn looks() -> Vec<(String, Theme)> {
        let accents = [
            None,
            Some(rgb(0x3584e4)),
            Some(rgb(0xe66100)),
            Some(rgb(0xf5c211)),
            Some(rgb(0x813d9c)),
            Some(rgb(0x2ec27e)),
        ];
        let mut looks = Vec::new();
        for dark in [true, false] {
            for (name, base) in [
                ("one", Base::one(dark)),
                (
                    "mandara",
                    Base::mandara(
                        &if dark {
                            mandara_dark()
                        } else {
                            mandara_light()
                        },
                        dark,
                    ),
                ),
            ] {
                for accent in accents {
                    for more in [false, true] {
                        let label = format!("{name} dark={dark} accent={accent:?} more={more}");
                        looks.push((label, Theme::derive(&base, accent, more, SYSTEM_BODY)));
                    }
                }
            }
        }
        looks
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
    fn one_dark_is_zeds_own() {
        let theme = Theme::derive(&Base::one(true), None, false, SYSTEM_BODY);
        assert_eq!(theme.bg, rgb(0x2f343e));
        assert_eq!(theme.surface, rgb(0x282c33));
        assert_eq!(theme.hover, rgb(0x363c46));
        assert_eq!(theme.border, rgb(0x464b57));
        assert_eq!(theme.fg, rgb(0xdce0e5));
        assert_eq!(theme.accent, rgb(0x74ade8));
    }

    #[test]
    fn text_reads_on_every_ground_in_every_look() {
        for (label, t) in looks() {
            let ratio = if label.ends_with("more=true") {
                7.
            } else {
                4.5
            };
            let washes = [
                t.accent_tint,
                t.error_bg,
                t.warning_bg,
                t.success_bg,
                t.text_selection,
            ];
            let mut grounds = vec![t.bg, t.surface, t.element, t.hover, t.active];
            grounds.extend(
                [t.bg, t.surface]
                    .iter()
                    .flat_map(|face| washes.iter().map(|wash| face.blend(*wash))),
            );
            for ground in &grounds {
                for (name, fg) in [
                    ("fg", t.fg),
                    ("muted", t.muted),
                    ("accent_text", t.accent_text),
                ] {
                    assert!(
                        color::reads(fg, &[*ground], ratio),
                        "{label}: {name} on {ground:?}"
                    );
                }
            }
            let selected = t.surface.blend(t.text_selection);
            assert!(
                color::reads(t.fg, &[selected], ratio),
                "{label}: selected text"
            );
        }
    }

    #[test]
    fn status_colors_read_on_the_panel_and_the_fields() {
        for (label, t) in looks() {
            let ratio = if label.ends_with("more=true") {
                7.
            } else {
                4.5
            };
            for (name, c) in [
                ("success", t.success),
                ("warning", t.warning),
                ("error", t.error),
            ] {
                assert!(
                    color::reads(c, &[t.bg, t.surface], ratio),
                    "{label}: {name}"
                );
            }
        }
    }

    #[test]
    fn marks_and_hints_stand_out_where_they_are_drawn() {
        for (label, t) in looks() {
            let more = label.ends_with("more=true");
            let mark = if more { 4.5 } else { 3. };
            for (name, c) in [("accent", t.accent), ("border_focused", t.border_focused)] {
                assert!(color::reads(c, &[t.bg, t.surface], mark), "{label}: {name}");
            }
            let hint = if more { 4.5 } else { 3. };
            assert!(
                color::reads(t.placeholder, &[t.bg, t.surface], hint),
                "{label}: placeholder"
            );
            if more {
                assert!(
                    color::reads(t.border, &[t.bg, t.surface], 3.),
                    "{label}: border"
                );
            }
        }
    }

    #[test]
    fn fields_stand_apart_from_the_dialog() {
        for (label, t) in looks() {
            assert!(
                color::contrast(color::luminance(t.bg), color::luminance(t.surface))
                    >= CHROME - 1e-3,
                "{label}"
            );
        }
    }

    #[test]
    fn mandara_surfaces_replace_ones_only_when_the_scheme_agrees() {
        let appearance = Appearance {
            palette: Some(mandara_dark()),
            ..Appearance::default()
        };
        let dark = Theme::with(true, &appearance);
        assert_eq!(dark.bg, rgb(0x211e24));
        assert_eq!(dark.surface, rgb(0x151218));
        // A light scheme with a dark palette (Mandara mid-switch) stays One Light.
        let light = Theme::with(false, &appearance);
        assert_eq!(light.bg, rgb(0xebebec));
    }

    #[test]
    fn the_desktops_accent_wins_over_mandaras() {
        let appearance = Appearance {
            accent: Some(rgb(0x2ec27e)),
            palette: Some(mandara_dark()),
            ..Appearance::default()
        };
        let green = Theme::with(true, &appearance);
        let plain = Theme::with(
            true,
            &Appearance {
                palette: Some(mandara_dark()),
                ..Appearance::default()
            },
        );
        assert_ne!(green.accent, plain.accent);
        assert_eq!(
            plain.accent,
            color::readable(rgb(0xd8bafb), &[plain.bg, plain.surface], 3.)
        );
    }

    #[test]
    fn palettes_parse_hex_with_and_without_alpha() {
        assert_eq!(hex("#ffffff"), Some(rgb(0xffffff)));
        let translucent = hex("#00000080").unwrap();
        assert!((translucent.a - 128. / 255.).abs() < 1e-6);
        assert_eq!(hex("ffffff"), None);
        assert_eq!(hex("#fff"), None);
        assert_eq!(hex("#ggggggg"), None);
        assert!(Palette::parse(&keys(&[("bg", "#000000")])).is_none());
        let palette = mandara_dark();
        assert!(palette.dark());
        assert!(!mandara_light().dark());
    }

    #[test]
    fn mandaras_border_is_kept_only_while_it_stands_out_like_ones() {
        let normal = Base::mandara(&mandara_dark(), true);
        // A translucent gray at a third of the way, as Mandara publishes it.
        assert_eq!(
            normal.border,
            mandara_dark().surface.blend(hex("#958e9959").unwrap())
        );
        let mut stepped = mandara_dark();
        stepped.border = None;
        let step = Base::mandara(&stepped, true).border;
        assert_ne!(normal.border, step);
        let mut loud = mandara_dark();
        loud.border = hex("#ffffff");
        assert_eq!(Base::mandara(&loud, true).border, step);
    }

    #[test]
    fn the_desktops_own_fonts_come_first() {
        let chain = font_chain("KDE");
        assert_eq!(chain[0], "Noto Sans");
        assert_eq!(
            &font_chain("ubuntu:GNOME")[..2],
            ["Adwaita Sans", "Cantarell"]
        );
        assert_eq!(font_chain("sway"), COMMON_FONTS);
        // Zed's own font follows them.
        assert_eq!(chain[1], "IBM Plex Sans");
    }

    #[test]
    fn the_desktops_font_wins_when_it_loads_else_the_chain_is_walked() {
        let chain = font_chain("GNOME");
        let has = |installed: &'static [&'static str]| move |f: &str| installed.contains(&f);
        assert_eq!(
            pick_font(Some("Ubuntu"), &chain, has(&["Ubuntu", "Cantarell"])),
            "Ubuntu"
        );
        assert_eq!(
            pick_font(Some("Ubuntu"), &chain, has(&["Cantarell", "Inter"])),
            "Cantarell"
        );
        assert_eq!(
            pick_font(None, &chain, has(&["Inter", "DejaVu Sans"])),
            "Inter"
        );
        assert_eq!(pick_font(None, &chain, has(&[])), "Adwaita Sans");
    }
}
