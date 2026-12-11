//! Small building blocks shared by every dialog: buttons, rows, switches, icons.
//!
//! Their look is skwir's (`crates/ui/src/controls.rs`, `modal.rs`; Apache-2.0): one control
//! height, outlined buttons on the field ground, the chosen row a solid selection fill,
//! a 36 x 20 switch and a 16 px check box.

use std::{borrow::Cow, path::PathBuf};

use gpui::{
    AnyElement, AssetSource, Div, ElementId, FontWeight, InteractiveElement, IntoElement,
    ObjectFit, ParentElement, Rems, Rgba, SharedString, Stateful, Styled, StyledImage, div, img,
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

/// Height shared by every single-line control so rows align, at 100 % text size
/// (skwir's `controls::HEIGHT`).
pub const HEIGHT: f32 = 28.0;

/// A length written at 100 % text size (14 px body, a 16 px rem), laid out in rems so it
/// grows with the desktop's text size, as skwir's `sizes::sized` does.
pub fn sized(at_100: f32) -> Rems {
    rems(at_100 / 16.0)
}

/// Small text: nine tenths of the body (skwir's `sizes::Text::Small`), for a note read after
/// the body text it stands beside.
pub fn small<T: Styled>(el: T) -> T {
    el.text_size(rems(0.875 * 0.9))
}

/// A tinted SVG from `assets/icons`.
pub fn icon(name: &str, size: f32, color: Rgba) -> impl IntoElement {
    svg()
        .path(format!("icons/{name}.svg"))
        .size(px(size))
        .flex_none()
        .text_color(color)
}

#[derive(Clone, Copy, PartialEq)]
pub enum Kind {
    Primary,
    Secondary,
    Danger,
}

/// A button; the caller attaches `on_click`. A `disabled` button is muted and inert.
///
/// skwir draws every button the same: outlined on the field ground, the label in `text`,
/// `error` for a destructive one, `hover` laid over it under the pointer. The answer is
/// told apart by the accent as its outline, the colour skwir draws a focused control's edge
/// in.
pub fn button(
    id: impl Into<ElementId>,
    label: impl Into<SharedString>,
    kind: Kind,
    disabled: bool,
    t: &Theme,
) -> Stateful<Div> {
    let (edge, fg) = match kind {
        Kind::Primary => (t.accent, t.fg),
        Kind::Secondary => (t.border, t.fg),
        Kind::Danger => (t.border, t.error),
    };
    let hover = t.surface_2;
    let el = div()
        .id(id)
        .flex()
        .flex_none()
        .items_center()
        .justify_center()
        .gap(sized(6.0))
        .h(sized(HEIGHT))
        .px_3()
        .rounded_md()
        .border_1()
        .border_color(edge)
        .bg(t.surface)
        .text_color(fg)
        .text_sm()
        .whitespace_nowrap()
        .child(label.into());
    if disabled {
        el.text_color(t.muted).border_color(t.border)
    } else {
        el.cursor_pointer().hover(move |s| s.bg(hover))
    }
}

/// A selectable list row; the caller fills it and attaches `on_click`. The chosen row is a
/// solid selection fill with its own text colour, as in skwir's lists; children that set a
/// colour of their own take [`row_fg`] and [`row_muted`].
pub fn row(id: impl Into<ElementId>, selected: bool, t: &Theme) -> Stateful<Div> {
    let hover = t.surface_2;
    div()
        .id(id)
        .flex()
        .items_center()
        .gap_3()
        .px_3()
        .py_1()
        .min_h(sized(26.0))
        .rounded_md()
        .cursor_pointer()
        .when(selected, |s| {
            s.bg(t.selection_bg).text_color(t.selection_fg)
        })
        .when(!selected, move |s| s.hover(move |s| s.bg(hover)))
}

/// The text colour of a row's main line: `fg`, or the selection's ink where it is chosen.
pub fn row_fg(selected: bool, t: &Theme) -> Rgba {
    if selected { t.selection_fg } else { t.fg }
}

/// The text colour of a row's secondary line: `muted`, kept readable where it is chosen.
pub fn row_muted(selected: bool, t: &Theme) -> Rgba {
    if selected { t.selection_muted } else { t.muted }
}

/// The box a list sits in: the field ground, a border, rounded, as skwir's picker lists
/// (`modal::Rows::boxed`).
pub fn list_box(t: &Theme) -> Div {
    div()
        .py_1()
        .rounded_md()
        .border_1()
        .border_color(t.border)
        .bg(t.surface)
}

/// The frame of a text field: the field ground, a border, the accent's while `focused`
/// (skwir's `controls::field`).
pub fn field_frame(focused: bool, t: &Theme) -> Div {
    div()
        .flex()
        .items_center()
        .gap(sized(6.0))
        .h(sized(HEIGHT))
        .px_2()
        .rounded_md()
        .bg(t.surface)
        .border_1()
        .border_color(if focused { t.accent } else { t.border })
}

/// An on/off switch, 36 x 20 px at every text size; the caller attaches `on_click`.
///
/// skwir's `controls::pill`: the track is the accent when on and the border colour when
/// off; the knob is the ink on the accent when on and white when off.
pub fn switch(id: impl Into<ElementId>, on: bool, t: &Theme) -> Stateful<Div> {
    div()
        .id(id)
        .flex()
        .flex_none()
        .items_center()
        .w(px(36.0))
        .h(px(20.0))
        .px(px(3.0))
        .rounded_full()
        .bg(if on { t.accent } else { t.border })
        .when(on, |s| s.justify_end())
        .cursor_pointer()
        .child(
            div()
                .size(px(14.0))
                .rounded_full()
                .bg(if on { t.accent_fg } else { white() }),
        )
}

/// A checkbox, 16 px at every text size; the caller attaches `on_click`.
///
/// skwir's `controls::check_box`: filled with its tick when on, an outline when off.
pub fn checkbox(id: impl Into<ElementId>, checked: bool, t: &Theme) -> Stateful<Div> {
    let mut b = div()
        .id(id)
        .flex()
        .flex_none()
        .items_center()
        .justify_center()
        .size(px(16.0))
        .rounded_sm()
        .border_1()
        .border_color(if checked { t.accent } else { t.muted })
        .when(checked, |s| s.bg(t.accent))
        .cursor_pointer();
    if checked {
        b = b.child(icon("check", 12.0, t.accent_fg));
    }
    b
}

/// White, the knob of a switch that is off.
fn white() -> Rgba {
    Rgba {
        r: 1.0,
        g: 1.0,
        b: 1.0,
        a: 1.0,
    }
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
            .bg(t.border)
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
            .text_color(t.fg_2)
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
