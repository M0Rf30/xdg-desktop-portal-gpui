//! Single-line text fields: gpui-ce's editable text element (selection, clipboard, IME, undo)
//! with the dialog styling: skwir's field look (`controls::field`): body text in `text`,
//! `muted` placeholder, the selection's own ground for selected text. Put the field in
//! `widgets::field_frame` for its box.

use gpui::{
    App, AppContext, Context, Entity, FocusHandle, Focusable, IntoElement, SharedString, Styled,
    Window, rgb_to_hsla,
};
use gpui_ce_elements::editable_text::{
    StringStorage,
    actions::{DEFAULT_INPUT_CONTEXT, default_bindings},
    text_input,
};

pub use gpui_ce_elements::editable_text::{EditableTextState as InputState, TextChanged};

use crate::theme::Theme;

/// Registers the editing key bindings; call once at startup.
pub fn bind_keys(cx: &mut App) {
    cx.bind_keys(default_bindings().as_keybindings(Some(DEFAULT_INPUT_CONTEXT)));
    // The field's own Escape only blurs it; in a dialog it cancels, like everywhere else.
    cx.bind_keys([gpui::KeyBinding::new(
        "escape",
        crate::dialog::Cancel,
        Some(DEFAULT_INPUT_CONTEXT),
    )]);
}

pub fn new_state<T: 'static>(cx: &mut Context<T>) -> Entity<InputState> {
    cx.new(|cx| InputState::new(StringStorage::default(), cx))
}

/// A state holding `text` already.
pub fn new_state_with<T: 'static>(text: &str, cx: &mut Context<T>) -> Entity<InputState> {
    let state = new_state(cx);
    set_text(&state, text, cx);
    state
}

/// The field `id` bound to `state`.
pub fn field(
    id: &'static str,
    state: &Entity<InputState>,
    placeholder: impl Into<SharedString>,
    t: &Theme,
) -> impl IntoElement {
    text_input(id)
        .state(state.downgrade())
        .placeholder(placeholder)
        .placeholder_color(rgb_to_hsla(t.muted))
        .caret_color(rgb_to_hsla(t.fg))
        .caret_blink_interval_500ms()
        .selection_color(rgb_to_hsla(t.selection_bg))
        .w_full()
        .min_h_auto()
        .max_h_auto()
        .whitespace_nowrap()
        .text_sm()
}

pub fn text(state: &Entity<InputState>, cx: &App) -> String {
    state.read(cx).as_str().to_string()
}

pub fn set_text(state: &Entity<InputState>, text: &str, cx: &mut App) {
    state.update(cx, |s, cx| s.emplace(text, cx));
}

pub fn focus_handle(state: &Entity<InputState>, cx: &App) -> FocusHandle {
    state.read(cx).focus_handle(cx)
}

pub fn focus(state: &Entity<InputState>, window: &mut Window, cx: &mut App) {
    window.focus(&focus_handle(state, cx), cx);
}
