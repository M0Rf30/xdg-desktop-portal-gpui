//! Small building blocks shared by every dialog: buttons, rows, switches, icons.
//!
//! Their look is Zed's (see [`crate::theme`] for where the values come from): outlined
//! buttons with a tinted accent for the answer, list items that fill neutrally when chosen,
//! a 32 x 20 switch and a 16 px check box.

use std::{borrow::Cow, path::PathBuf};

use gpui::{
    Anchor, AnyElement, AssetSource, Div, ElementId, FontWeight, InteractiveElement, IntoElement,
    ObjectFit, ParentElement, Pixels, Rems, Rgba, SharedString, Stateful,
    StatefulInteractiveElement, Styled, StyledImage, Transformation, anchored, deferred, div, img,
    prelude::FluentBuilder, px, rems, svg,
};

use crate::theme::Theme;

/// The SVGs in `assets/icons`, served to `svg()` as `icons/NAME.svg`.
pub struct Icons(&'static [(&'static str, &'static [u8])]);

impl AssetSource for Icons {
    fn load(&self, path: &str) -> gpui::Result<Option<Cow<'static, [u8]>>> {
        Ok(self
            .0
            .iter()
            .find(|(name, _)| *name == path)
            .map(|(_, bytes)| Cow::Borrowed(*bytes)))
    }

    fn list(&self, path: &str) -> gpui::Result<Vec<SharedString>> {
        Ok(self
            .0
            .iter()
            .filter(|(name, _)| name.starts_with(path))
            .map(|(name, _)| SharedString::from(*name))
            .collect())
    }
}

pub fn assets() -> Icons {
    static ICONS: &[(&str, &[u8])] = include!(concat!(env!("OUT_DIR"), "/icons.rs"));
    Icons(ICONS)
}

/// Height shared by every single-line control so rows align, at 100 % text size: Zed's
/// medium button.
pub const HEIGHT: f32 = 28.0;

/// A length written at 100 % text size (14 px body, a 16 px rem), laid out in rems so it
/// grows with the desktop's text size.
pub fn sized(at_100: f32) -> Rems {
    rems(at_100 / 16.0)
}

/// Small text: Zed's 12 px, for a note read after the body text it stands beside.
pub fn small<T: Styled>(el: T) -> T {
    el.text_size(rems(0.75))
}

/// Layout that follows the reading direction: right to left in Arabic, Hebrew and Persian,
/// mirroring a box as GTK does. Every method is a no-op in the other languages.
pub trait Mirrored: Styled + Sized {
    /// For a horizontal flex row whose order is meaningful: its children run from the right.
    /// Use [`justify_trailing`](Self::justify_trailing) to pack them against an edge.
    fn mirrored(self) -> Self {
        if crate::i18n::rtl() {
            self.flex_row_reverse()
        } else {
            self
        }
    }

    /// Packs the children against the trailing edge of the row, the right in a left-to-right
    /// language, the left in a right-to-left one. (`justify_end` is the right edge whatever the
    /// direction of the row.)
    fn justify_trailing(self) -> Self {
        if crate::i18n::rtl() {
            self.justify_start()
        } else {
            self.justify_end()
        }
    }

    /// Aligns text to the end of the line: the right edge, or the left in a right-to-left
    /// language. For a column of figures.
    fn text_end(self) -> Self {
        if crate::i18n::rtl() {
            self.text_left()
        } else {
            self.text_right()
        }
    }
}

impl<T: Styled> Mirrored for T {}

/// Which side of its parent a [`popover`] opens on.
#[derive(Clone, Copy, PartialEq)]
pub enum Opens {
    /// Under the parent: its top edge is `gap` below the parent's top edge.
    Below,
    /// Over the parent: its bottom edge is `gap` above the parent's top edge.
    Above,
}

/// Opens `popup` over the other content, aligned with the leading edge of its parent, which
/// must be positioned (`.relative()`): the left edge in a left-to-right language and the right
/// edge in a right-to-left one, as a GTK menu does. `gap` is the distance from the parent's top
/// edge to the popup's near edge.
pub fn popover(popup: impl IntoElement, opens: Opens, gap: Pixels) -> impl IntoElement {
    let rtl = crate::i18n::rtl();
    let anchor = match (opens, rtl) {
        (Opens::Below, false) => Anchor::TopLeft,
        (Opens::Below, true) => Anchor::TopRight,
        (Opens::Above, false) => Anchor::BottomLeft,
        (Opens::Above, true) => Anchor::BottomRight,
    };
    // A zero-sized marker on the leading edge: the anchored popup is laid out at its origin.
    div()
        .absolute()
        .top(gap)
        .map(|marker| {
            if rtl {
                marker.right_0()
            } else {
                marker.left_0()
            }
        })
        .child(deferred(anchored().anchor(anchor).child(popup)).priority(1))
}

/// A tinted SVG from `assets/icons`.
pub fn icon(name: &str, size: f32, color: Rgba) -> impl IntoElement {
    svg()
        .path(format!("icons/{name}.svg"))
        .size(px(size))
        .flex_none()
        .text_color(color)
}

/// An icon that points along the reading direction (a chevron or an arrow); it is flipped
/// left to right in a right-to-left language.
pub fn icon_dir(name: &str, size: f32, color: Rgba) -> impl IntoElement {
    svg()
        .path(format!("icons/{name}.svg"))
        .size(px(size))
        .flex_none()
        .text_color(color)
        .when(crate::i18n::rtl(), |s| {
            s.with_transformation(Transformation::scale(gpui::size(-1.0, 1.0)))
        })
}

#[derive(Clone, Copy, PartialEq)]
pub enum Kind {
    Primary,
    Secondary,
    Danger,
}

/// A wash laid a little heavier, for a tinted button under the pointer.
fn stronger(wash: Rgba) -> Rgba {
    wash.opacity((wash.a * 1.6).min(1.))
}

/// A button; the caller attaches `on_click`. A `disabled` button is muted and inert.
///
/// Zed's modal buttons: an outlined one on the button face, the label in `text`; the answer
/// (`Primary`) and a destructive one (`Danger`) are tinted, the accent's or the error's
/// wash with its edge, the label still in `text`. The pointer lays Zed's ghost hover over an
/// outlined button and a heavier wash over a tinted one.
pub fn button(
    id: impl Into<ElementId>,
    label: impl Into<SharedString>,
    kind: Kind,
    disabled: bool,
    t: &Theme,
) -> Stateful<Div> {
    let (face, edge, hover_face, hover_edge) = match kind {
        Kind::Secondary => (t.element, t.border_variant, t.hover, t.border),
        Kind::Primary => (
            t.accent_tint,
            t.accent_border,
            stronger(t.accent_tint),
            t.accent_border,
        ),
        Kind::Danger => (
            t.error_bg,
            t.error_border,
            stronger(t.error_bg),
            t.error_border,
        ),
    };
    let pressed = t.active;
    let el = div()
        .id(id)
        .flex()
        .flex_none()
        .items_center()
        .justify_center()
        .gap(sized(4.0))
        .h(sized(HEIGHT))
        .px(sized(8.0))
        .rounded_sm()
        .border_1()
        .border_color(edge)
        .bg(face)
        .text_color(t.fg)
        .text_sm()
        .whitespace_nowrap()
        .child(label.into());
    if disabled {
        el.bg(t.element)
            .text_color(t.placeholder)
            .border_color(t.border_variant)
    } else {
        el.cursor_pointer()
            .hover(move |s| s.bg(hover_face).border_color(hover_edge))
            .active(move |s| s.bg(pressed))
    }
}

/// The frame of a segmented control, Zed's toggle button group: a bordered strip on the
/// button face with its segments a little inside it.
pub fn segmented(t: &Theme) -> Div {
    div()
        .flex()
        .mirrored()
        .flex_none()
        .items_center()
        .gap(px(2.0))
        .p(px(2.0))
        .rounded_md()
        .border_1()
        .border_color(t.border_variant)
        .bg(t.element)
}

/// One segment of [`segmented`]: the chosen one takes the neutral `active` fill and its
/// edge in `text`, the others stay flat in `muted` and lighten under the pointer.
pub fn segment(
    id: impl Into<ElementId>,
    label: impl Into<SharedString>,
    active: bool,
    t: &Theme,
) -> Stateful<Div> {
    let hover = t.hover;
    div()
        .id(id)
        .flex()
        .items_center()
        .h(sized(22.0))
        .px(sized(8.0))
        .rounded_sm()
        .border_1()
        .text_sm()
        .whitespace_nowrap()
        .cursor_pointer()
        .when(active, |s| {
            s.bg(t.active).border_color(t.border).text_color(t.fg)
        })
        .when(!active, move |s| {
            s.border_color(gpui::transparent_black())
                .text_color(t.muted)
                .hover(move |s| s.bg(hover))
        })
        .child(label.into())
}

/// A selectable list row; the caller fills it and attaches `on_click`. Zed's inset list
/// item: the chosen row is the neutral `active` fill with its text unchanged, the one under
/// the pointer the lighter `hover` one.
pub fn row(id: impl Into<ElementId>, selected: bool, t: &Theme) -> Stateful<Div> {
    let (hover, pressed) = (t.hover, t.active);
    div()
        .id(id)
        .flex()
        .mirrored()
        .items_center()
        .gap(sized(6.0))
        .px(sized(6.0))
        .py_1()
        .min_h(sized(HEIGHT))
        .rounded_sm()
        .cursor_pointer()
        .when(selected, |s| s.bg(t.active))
        .when(!selected, move |s| {
            s.hover(move |s| s.bg(hover)).active(move |s| s.bg(pressed))
        })
}

/// The box a list sits in: the editor ground, a variant border, rounded, with the rows a
/// little inside it.
pub fn list_box(t: &Theme) -> Div {
    div()
        .p_1()
        .rounded_md()
        .border_1()
        .border_color(t.border_variant)
        .bg(t.surface)
}

/// A panel for one group of content, an option or a preview: the editor ground with a
/// variant border, rounded.
pub fn card(t: &Theme) -> Div {
    div()
        .rounded_md()
        .border_1()
        .border_color(t.border_variant)
        .bg(t.surface)
}

/// A small floating label over a picture, Zed's popover: the panel's ground, its border and
/// a soft shadow.
pub fn chip(t: &Theme) -> Div {
    div()
        .px_3()
        .py_1()
        .rounded_md()
        .border_1()
        .border_color(t.border)
        .bg(t.bg)
        .text_color(t.fg)
        .shadow_md()
}

/// A boxed note that needs attention, Zed's warning banner: the warning's wash and edge, the
/// text in the normal colour.
pub fn callout(t: &Theme) -> Div {
    div()
        .flex()
        .flex_col()
        .gap_2()
        .p_2()
        .rounded_md()
        .border_1()
        .border_color(t.warning_border)
        .bg(t.warning_bg)
        .text_color(t.fg)
}

/// A square button holding an icon, Zed's icon button: the button face and its edge, a
/// ghost hover; dimmed and inert when not `enabled`. The caller attaches `on_click`.
pub fn icon_button(
    id: impl Into<ElementId>,
    name: &str,
    enabled: bool,
    t: &Theme,
) -> Stateful<Div> {
    let hover = t.hover;
    div()
        .id(id)
        .flex()
        .flex_none()
        .items_center()
        .justify_center()
        .size(sized(HEIGHT))
        .rounded_sm()
        .border_1()
        .border_color(t.border_variant)
        .bg(t.element)
        .opacity(if enabled { 1.0 } else { 0.45 })
        .when(enabled, move |s| {
            s.cursor_pointer().hover(move |s| s.bg(hover))
        })
        .child(icon(name, 14.0, t.fg))
}

/// The frame of a text field, Zed's input field: the editor ground, a variant border, the
/// focus colour's while `focused`.
pub fn field_frame(focused: bool, t: &Theme) -> Div {
    div()
        .flex()
        .mirrored()
        .items_center()
        .gap(sized(4.0))
        .h(sized(HEIGHT))
        .px_2()
        .rounded_md()
        .bg(t.surface)
        .border_1()
        .border_color(if focused {
            t.border_focused
        } else {
            t.border_variant
        })
}

/// An on/off switch, 32 x 20 px at every text size; the caller attaches `on_click`.
///
/// Zed's switch: a pill whose track is the accent at 40 % with a faint accent edge when on
/// and the panel with the border colour when off, and a 12 px thumb in the text colour.
pub fn switch(id: impl Into<ElementId>, on: bool, t: &Theme) -> Stateful<Div> {
    div()
        .id(id)
        .flex()
        .mirrored()
        .flex_none()
        .items_center()
        .w(px(32.0))
        .h(px(20.0))
        .px(px(2.0))
        .rounded_full()
        .border_1()
        .border_color(if on {
            t.accent_text.opacity(0.2)
        } else {
            t.border
        })
        .bg(if on { t.accent.opacity(0.4) } else { t.bg })
        .when(on, |s| s.justify_trailing())
        .cursor_pointer()
        .child(div().size(px(12.0)).rounded_full().bg(t.fg))
}

/// A checkbox, 16 px at every text size; the caller attaches `on_click`.
///
/// Zed's checkbox: a 2 px-rounded box with the border colour, the panel's colour and an
/// accent tick when checked.
pub fn checkbox(id: impl Into<ElementId>, checked: bool, t: &Theme) -> Stateful<Div> {
    let hover_edge = t.border.opacity(0.7);
    let mut b = div()
        .id(id)
        .flex()
        .flex_none()
        .items_center()
        .justify_center()
        .size(px(16.0))
        .rounded_xs()
        .border_1()
        .border_color(t.border)
        .when(checked, |s| s.bg(t.bg))
        .cursor_pointer()
        .hover(move |s| s.border_color(hover_edge));
    if checked {
        b = b.child(icon("check", 14.0, t.accent_text));
    }
    b
}

/// An image file (PNG, SVG, …) as an app icon, else a rounded tile with the name's initial.
pub fn app_icon(path: Option<PathBuf>, name: &str, size: f32, t: &Theme) -> AnyElement {
    let tile = div()
        .size(px(size))
        .flex_none()
        .rounded(px(size * 0.2))
        .overflow_hidden();
    match path {
        Some(path) => tile
            .child(img(path).size_full().object_fit(ObjectFit::Contain))
            .into_any_element(),
        None => tile
            .bg(t.element)
            .flex()
            .items_center()
            .justify_center()
            .text_color(t.muted)
            .text_size(px(size * 0.42))
            .font_weight(FontWeight::SEMIBOLD)
            .child(initial(name))
            .into_any_element(),
    }
}

/// A round user picture, else the initial of `name`.
pub fn avatar(path: Option<PathBuf>, name: &str, size: f32, t: &Theme) -> AnyElement {
    let disc = div()
        .size(px(size))
        .flex_none()
        .rounded_full()
        .overflow_hidden();
    match path {
        Some(path) => disc
            .child(
                img(path)
                    .size_full()
                    .rounded_full()
                    .object_fit(ObjectFit::Cover),
            )
            .into_any_element(),
        None => disc
            .bg(t.accent_tint)
            .flex()
            .items_center()
            .justify_center()
            .text_color(t.fg)
            .text_size(px(size * 0.45))
            .font_weight(FontWeight::SEMIBOLD)
            .child(initial(name))
            .into_any_element(),
    }
}

fn initial(name: &str) -> String {
    name.chars()
        .next()
        .map(|c| c.to_uppercase().to_string())
        .unwrap_or_default()
}

/// A quiet line of text in the muted colour.
pub fn note(text: impl Into<SharedString>, t: &Theme) -> impl IntoElement {
    div().text_sm().text_color(t.muted).child(text.into())
}

/// A small label above a group of controls or a field, in the muted colour.
pub fn label(text: impl Into<SharedString>, t: &Theme) -> impl IntoElement {
    small(div())
        .font_weight(FontWeight::MEDIUM)
        .text_color(t.muted)
        .child(text.into())
}
