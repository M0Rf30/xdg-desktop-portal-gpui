//! Single-line text fields for the dialogs: selection, clipboard, IME, word movement, undo and
//! a blinking caret. Built on gpui's `EntityInputHandler`, after the official `input` example,
//! and styled like Zed's input: body text in `text`, the placeholder colour for the hint, the
//! accent wash for selected text. Put the field in `widgets::field_frame` for its box.
//!
//! Enter and Tab are not bound in the field: Enter reaches the dialog's `Confirm`, Escape its
//! `Cancel`.

use std::{ops::Range, time::Duration};

use gpui::{
    App, AppContext, Bounds, ClipboardItem, ContentMask, Context, CursorStyle, Element, ElementId,
    ElementInputHandler, Entity, EntityInputHandler, EventEmitter, FocusHandle, Focusable,
    GlobalElementId, Hsla, InspectorElementId, InteractiveElement, IntoElement, KeyBinding,
    LayoutId, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, PaintQuad, ParentElement,
    Pixels, Point, RenderOnce, ShapedLine, SharedString, Style, Styled, TextAlign, TextRun,
    UTF16Selection, UnderlineStyle, Window, actions, div, fill, point, px, relative, size,
};
use unicode_segmentation::UnicodeSegmentation;

use crate::theme::Theme;

actions!(
    portal_input,
    [
        Backspace,
        Delete,
        DeleteWordLeft,
        DeleteWordRight,
        Left,
        Right,
        WordLeft,
        WordRight,
        SelectLeft,
        SelectRight,
        SelectWordLeft,
        SelectWordRight,
        Home,
        End,
        SelectHome,
        SelectEnd,
        SelectAll,
        Copy,
        Cut,
        Paste,
        Undo,
        Redo,
        ShowCharacterPalette,
    ]
);

const CONTEXT: &str = "InputState";
const BLINK: Duration = Duration::from_millis(500);
const UNDO_DEPTH: usize = 100;
const CARET_W: Pixels = px(1.5);

/// Emitted whenever the text changes, by typing, pasting, undo or [`InputState::emplace`].
pub struct TextChanged;

/// Registers the editing key bindings; call once at startup.
pub fn bind_keys(cx: &mut App) {
    let ctx = Some(CONTEXT);
    cx.bind_keys([
        KeyBinding::new("backspace", Backspace, ctx),
        KeyBinding::new("delete", Delete, ctx),
        KeyBinding::new("ctrl-backspace", DeleteWordLeft, ctx),
        KeyBinding::new("ctrl-delete", DeleteWordRight, ctx),
        KeyBinding::new("left", Left, ctx),
        KeyBinding::new("right", Right, ctx),
        KeyBinding::new("ctrl-left", WordLeft, ctx),
        KeyBinding::new("ctrl-right", WordRight, ctx),
        KeyBinding::new("shift-left", SelectLeft, ctx),
        KeyBinding::new("shift-right", SelectRight, ctx),
        KeyBinding::new("ctrl-shift-left", SelectWordLeft, ctx),
        KeyBinding::new("ctrl-shift-right", SelectWordRight, ctx),
        KeyBinding::new("home", Home, ctx),
        KeyBinding::new("end", End, ctx),
        KeyBinding::new("shift-home", SelectHome, ctx),
        KeyBinding::new("shift-end", SelectEnd, ctx),
        KeyBinding::new("ctrl-a", SelectAll, ctx),
        KeyBinding::new("ctrl-c", Copy, ctx),
        KeyBinding::new("ctrl-x", Cut, ctx),
        KeyBinding::new("ctrl-v", Paste, ctx),
        KeyBinding::new("ctrl-z", Undo, ctx),
        KeyBinding::new("ctrl-shift-z", Redo, ctx),
        // The field's own Escape would only blur it; in a dialog it cancels, like everywhere else.
        KeyBinding::new("escape", crate::dialog::Cancel, ctx),
        KeyBinding::new("ctrl-space", ShowCharacterPalette, ctx),
    ]);
}

/// Text and selection, saved for undo.
struct Snapshot {
    content: SharedString,
    selected: Range<usize>,
}

pub struct InputState {
    focus_handle: FocusHandle,
    content: SharedString,
    /// Byte range of the selection; empty for a caret.
    selected: Range<usize>,
    selection_reversed: bool,
    /// Byte range of the IME composition.
    marked: Option<Range<usize>>,
    last_layout: Option<ShapedLine>,
    last_bounds: Option<Bounds<Pixels>>,
    /// How far the text is scrolled to the left, so the caret stays in view.
    scroll_x: Pixels,
    is_selecting: bool,
    caret_on: bool,
    blinking: bool,
    /// The platform's view of the text or selection is stale. Settled at the next paint, so
    /// that edits need no window.
    platform_stale: bool,
    undo: Vec<Snapshot>,
    redo: Vec<Snapshot>,
    /// The last edit typed one plain character; the next one joins its undo step.
    typing: bool,
}

impl EventEmitter<TextChanged> for InputState {}

impl Focusable for InputState {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

/// A new, empty field.
pub fn new_state<T: 'static>(cx: &mut Context<T>) -> Entity<InputState> {
    cx.new(InputState::new)
}

/// A state holding `text` already.
pub fn new_state_with<T: 'static>(text: &str, cx: &mut Context<T>) -> Entity<InputState> {
    let state = new_state(cx);
    set_text(&state, text, cx);
    state
}

pub fn text(state: &Entity<InputState>, cx: &App) -> String {
    state.read(cx).as_str().to_string()
}

pub fn set_text(state: &Entity<InputState>, text: &str, cx: &mut App) {
    state.update(cx, |s, cx| s.emplace(text, cx));
}

pub fn focus_handle(state: &Entity<InputState>, cx: &App) -> FocusHandle {
    state.read(cx).focus_handle.clone()
}

pub fn focus(state: &Entity<InputState>, window: &mut Window, cx: &mut App) {
    window.focus(&focus_handle(state, cx), cx);
}

impl InputState {
    fn new(cx: &mut Context<Self>) -> Self {
        Self {
            focus_handle: cx.focus_handle(),
            content: SharedString::default(),
            selected: 0..0,
            selection_reversed: false,
            marked: None,
            last_layout: None,
            last_bounds: None,
            scroll_x: Pixels::ZERO,
            is_selecting: false,
            caret_on: true,
            blinking: false,
            platform_stale: false,
            undo: Vec::new(),
            redo: Vec::new(),
            typing: false,
        }
    }

    pub fn as_str(&self) -> &str {
        &self.content
    }

    /// Replaces all of the text with `content` and moves the caret to its end. Emits
    /// [`TextChanged`]; can be undone like a typed edit.
    pub fn emplace(&mut self, content: &str, cx: &mut Context<Self>) {
        let len = self.content.len();
        self.edit(0..len, content, false, cx);
    }

    fn cursor(&self) -> usize {
        if self.selection_reversed {
            self.selected.start
        } else {
            self.selected.end
        }
    }

    /// The text, selection or caret changed: repaint and tell the platform.
    fn touch(&mut self, cx: &mut Context<Self>) {
        self.platform_stale = true;
        self.caret_on = true;
        cx.notify();
    }

    fn move_to(&mut self, offset: usize, cx: &mut Context<Self>) {
        self.selected = offset..offset;
        self.selection_reversed = false;
        self.typing = false;
        self.touch(cx);
    }

    fn select_to(&mut self, offset: usize, cx: &mut Context<Self>) {
        if self.selection_reversed {
            self.selected.start = offset;
        } else {
            self.selected.end = offset;
        }
        if self.selected.end < self.selected.start {
            self.selection_reversed = !self.selection_reversed;
            self.selected = self.selected.end..self.selected.start;
        }
        self.typing = false;
        self.touch(cx);
    }

    fn snapshot(&self) -> Snapshot {
        Snapshot {
            content: self.content.clone(),
            selected: self.selected.clone(),
        }
    }

    fn restore(&mut self, snapshot: Snapshot, cx: &mut Context<Self>) {
        self.content = snapshot.content;
        self.selected = snapshot.selected;
        self.selection_reversed = false;
        self.marked = None;
        self.typing = false;
        self.touch(cx);
        cx.emit(TextChanged);
    }

    /// Replaces `range` with `new_text`, leaves the caret after it, and records an undo
    /// step. `compose` marks `new_text` as an IME composition.
    fn edit(&mut self, range: Range<usize>, new_text: &str, compose: bool, cx: &mut Context<Self>) {
        let typing = !compose
            && range.is_empty()
            && new_text.graphemes(true).count() == 1
            && !new_text.chars().all(char::is_whitespace);
        if !(typing && self.typing) {
            if self.undo.len() == UNDO_DEPTH {
                self.undo.remove(0);
            }
            let before = self.snapshot();
            self.undo.push(before);
        }
        self.typing = typing;
        self.redo.clear();
        self.content = format!(
            "{}{}{}",
            &self.content[..range.start],
            new_text,
            &self.content[range.end..]
        )
        .into();
        let end = range.start + new_text.len();
        self.selected = end..end;
        self.selection_reversed = false;
        self.marked = (compose && !new_text.is_empty()).then_some(range.start..end);
        self.touch(cx);
        cx.emit(TextChanged);
    }

    fn undo(&mut self, _: &Undo, _: &mut Window, cx: &mut Context<Self>) {
        if let Some(snapshot) = self.undo.pop() {
            let now = self.snapshot();
            self.redo.push(now);
            self.restore(snapshot, cx);
        }
    }

    fn redo(&mut self, _: &Redo, _: &mut Window, cx: &mut Context<Self>) {
        if let Some(snapshot) = self.redo.pop() {
            let now = self.snapshot();
            self.undo.push(now);
            self.restore(snapshot, cx);
        }
    }

    fn left(&mut self, _: &Left, _: &mut Window, cx: &mut Context<Self>) {
        let to = if self.selected.is_empty() {
            self.previous_boundary(self.cursor())
        } else {
            self.selected.start
        };
        self.move_to(to, cx);
    }

    fn right(&mut self, _: &Right, _: &mut Window, cx: &mut Context<Self>) {
        let to = if self.selected.is_empty() {
            self.next_boundary(self.selected.end)
        } else {
            self.selected.end
        };
        self.move_to(to, cx);
    }

    fn word_left(&mut self, _: &WordLeft, _: &mut Window, cx: &mut Context<Self>) {
        self.move_to(self.previous_word(self.cursor()), cx);
    }

    fn word_right(&mut self, _: &WordRight, _: &mut Window, cx: &mut Context<Self>) {
        self.move_to(self.next_word(self.cursor()), cx);
    }

    fn select_left(&mut self, _: &SelectLeft, _: &mut Window, cx: &mut Context<Self>) {
        self.select_to(self.previous_boundary(self.cursor()), cx);
    }

    fn select_right(&mut self, _: &SelectRight, _: &mut Window, cx: &mut Context<Self>) {
        self.select_to(self.next_boundary(self.cursor()), cx);
    }

    fn select_word_left(&mut self, _: &SelectWordLeft, _: &mut Window, cx: &mut Context<Self>) {
        self.select_to(self.previous_word(self.cursor()), cx);
    }

    fn select_word_right(&mut self, _: &SelectWordRight, _: &mut Window, cx: &mut Context<Self>) {
        self.select_to(self.next_word(self.cursor()), cx);
    }

    fn home(&mut self, _: &Home, _: &mut Window, cx: &mut Context<Self>) {
        self.move_to(0, cx);
    }

    fn end(&mut self, _: &End, _: &mut Window, cx: &mut Context<Self>) {
        self.move_to(self.content.len(), cx);
    }

    fn select_home(&mut self, _: &SelectHome, _: &mut Window, cx: &mut Context<Self>) {
        self.select_to(0, cx);
    }

    fn select_end(&mut self, _: &SelectEnd, _: &mut Window, cx: &mut Context<Self>) {
        self.select_to(self.content.len(), cx);
    }

    fn select_all(&mut self, _: &SelectAll, _: &mut Window, cx: &mut Context<Self>) {
        self.selected = 0..self.content.len();
        self.selection_reversed = false;
        self.typing = false;
        self.touch(cx);
    }

    /// Deletes the selection, or the span from the caret to `to` when nothing is selected.
    fn delete_to(&mut self, to: usize, window: &Window, cx: &mut Context<Self>) {
        let range = if self.selected.is_empty() {
            let cursor = self.cursor();
            if to == cursor {
                window.play_system_bell();
                return;
            }
            to.min(cursor)..to.max(cursor)
        } else {
            self.selected.clone()
        };
        self.edit(range, "", false, cx);
    }

    fn backspace(&mut self, _: &Backspace, window: &mut Window, cx: &mut Context<Self>) {
        self.delete_to(self.previous_boundary(self.cursor()), window, cx);
    }

    fn delete(&mut self, _: &Delete, window: &mut Window, cx: &mut Context<Self>) {
        self.delete_to(self.next_boundary(self.cursor()), window, cx);
    }

    fn delete_word_left(
        &mut self,
        _: &DeleteWordLeft,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.delete_to(self.previous_word(self.cursor()), window, cx);
    }

    fn delete_word_right(
        &mut self,
        _: &DeleteWordRight,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.delete_to(self.next_word(self.cursor()), window, cx);
    }

    fn copy(&mut self, _: &Copy, _: &mut Window, cx: &mut Context<Self>) {
        if !self.selected.is_empty() {
            cx.write_to_clipboard(ClipboardItem::new_string(
                self.content[self.selected.clone()].to_string(),
            ));
        }
    }

    fn cut(&mut self, _: &Cut, _: &mut Window, cx: &mut Context<Self>) {
        if !self.selected.is_empty() {
            cx.write_to_clipboard(ClipboardItem::new_string(
                self.content[self.selected.clone()].to_string(),
            ));
            self.edit(self.selected.clone(), "", false, cx);
        }
    }

    fn paste(&mut self, _: &Paste, _: &mut Window, cx: &mut Context<Self>) {
        if let Some(text) = cx.read_from_clipboard().and_then(|item| item.text()) {
            let range = self.marked.clone().unwrap_or(self.selected.clone());
            self.edit(range, &single_line(&text), false, cx);
        }
    }

    fn show_character_palette(
        &mut self,
        _: &ShowCharacterPalette,
        window: &mut Window,
        _: &mut Context<Self>,
    ) {
        window.show_character_palette();
    }

    fn on_mouse_down(
        &mut self,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.is_selecting = true;
        window.request_virtual_keyboard();
        let at = self.index_for_mouse_position(event.position);
        if event.modifiers.shift {
            self.select_to(at, cx);
        } else {
            self.move_to(at, cx);
        }
    }

    fn on_mouse_up(&mut self, _: &MouseUpEvent, _: &mut Window, _: &mut Context<Self>) {
        self.is_selecting = false;
    }

    fn on_mouse_move(&mut self, event: &MouseMoveEvent, _: &mut Window, cx: &mut Context<Self>) {
        if self.is_selecting {
            let at = self.index_for_mouse_position(event.position);
            self.select_to(at, cx);
        }
    }

    fn index_for_mouse_position(&self, position: Point<Pixels>) -> usize {
        if self.content.is_empty() {
            return 0;
        }
        let (Some(bounds), Some(line)) = (self.last_bounds.as_ref(), self.last_layout.as_ref())
        else {
            return 0;
        };
        if position.y < bounds.top() {
            return 0;
        }
        if position.y > bounds.bottom() {
            return self.content.len();
        }
        line.closest_index_for_x(position.x - bounds.left() + self.scroll_x)
    }

    /// Toggles the caret every [`BLINK`] while the field has the focus.
    fn start_blinking(&mut self, window: &Window, cx: &mut Context<Self>) {
        if self.blinking {
            return;
        }
        self.blinking = true;
        cx.spawn_in(window, async move |this, cx| {
            loop {
                cx.background_executor().timer(BLINK).await;
                let more = this
                    .update_in(cx, |this, window, cx| {
                        let focused = this.focus_handle.is_focused(window);
                        if focused {
                            this.caret_on = !this.caret_on;
                        } else {
                            this.caret_on = true;
                            this.blinking = false;
                        }
                        cx.notify();
                        focused
                    })
                    .unwrap_or(false);
                if !more {
                    break;
                }
            }
        })
        .detach();
    }

    fn offset_from_utf16(&self, offset: usize) -> usize {
        let mut utf8 = 0;
        let mut utf16 = 0;
        for ch in self.content.chars() {
            if utf16 >= offset {
                break;
            }
            utf16 += ch.len_utf16();
            utf8 += ch.len_utf8();
        }
        utf8
    }

    fn offset_to_utf16(&self, offset: usize) -> usize {
        let mut utf16 = 0;
        let mut utf8 = 0;
        for ch in self.content.chars() {
            if utf8 >= offset {
                break;
            }
            utf8 += ch.len_utf8();
            utf16 += ch.len_utf16();
        }
        utf16
    }

    fn range_to_utf16(&self, range: &Range<usize>) -> Range<usize> {
        self.offset_to_utf16(range.start)..self.offset_to_utf16(range.end)
    }

    fn range_from_utf16(&self, range: &Range<usize>) -> Range<usize> {
        self.offset_from_utf16(range.start)..self.offset_from_utf16(range.end)
    }

    fn previous_boundary(&self, offset: usize) -> usize {
        self.content
            .grapheme_indices(true)
            .rev()
            .find_map(|(idx, _)| (idx < offset).then_some(idx))
            .unwrap_or(0)
    }

    fn next_boundary(&self, offset: usize) -> usize {
        self.content
            .grapheme_indices(true)
            .find_map(|(idx, _)| (idx > offset).then_some(idx))
            .unwrap_or(self.content.len())
    }

    /// The start of the word before `offset`, or of the one `offset` is inside.
    fn previous_word(&self, offset: usize) -> usize {
        self.content
            .split_word_bound_indices()
            .rev()
            .find(|(idx, word)| *idx < offset && !word.trim().is_empty())
            .map_or(0, |(idx, _)| idx)
    }

    /// The end of the word after `offset`, or of the one `offset` is inside.
    fn next_word(&self, offset: usize) -> usize {
        self.content
            .split_word_bound_indices()
            .find(|(idx, word)| idx + word.len() > offset && !word.trim().is_empty())
            .map_or(self.content.len(), |(idx, word)| idx + word.len())
    }
}

impl EntityInputHandler for InputState {
    fn text_for_range(
        &mut self,
        range_utf16: Range<usize>,
        actual_range: &mut Option<Range<usize>>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<String> {
        let range = self.range_from_utf16(&range_utf16);
        actual_range.replace(self.range_to_utf16(&range));
        Some(self.content[range].to_string())
    }

    fn selected_text_range(
        &mut self,
        _ignore_disabled_input: bool,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<UTF16Selection> {
        Some(UTF16Selection {
            range: self.range_to_utf16(&self.selected),
            reversed: self.selection_reversed,
        })
    }

    fn set_selected_text_range(
        &mut self,
        range_utf16: Range<usize>,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.selected = self.range_from_utf16(&range_utf16);
        self.selection_reversed = false;
        self.typing = false;
        self.touch(cx);
    }

    fn text_length_utf16(&mut self, _: &mut Window, _: &mut Context<Self>) -> Option<usize> {
        Some(self.content.encode_utf16().count())
    }

    fn marked_text_range(&self, _: &mut Window, _: &mut Context<Self>) -> Option<Range<usize>> {
        self.marked.as_ref().map(|range| self.range_to_utf16(range))
    }

    fn unmark_text(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        self.marked = None;
        self.touch(cx);
    }

    fn replace_text_in_range(
        &mut self,
        range_utf16: Option<Range<usize>>,
        new_text: &str,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let range = range_utf16
            .as_ref()
            .map(|range| self.range_from_utf16(range))
            .or(self.marked.clone())
            .unwrap_or(self.selected.clone());
        self.edit(range, &single_line(new_text), false, cx);
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        range_utf16: Option<Range<usize>>,
        new_text: &str,
        new_selected_range_utf16: Option<Range<usize>>,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let range = range_utf16
            .as_ref()
            .map(|range| self.range_from_utf16(range))
            .or(self.marked.clone())
            .unwrap_or(self.selected.clone());
        let start_utf16 = self.offset_to_utf16(range.start);
        self.edit(range, new_text, true, cx);
        if let Some(selected) = new_selected_range_utf16 {
            let inserted = new_text.encode_utf16().count();
            self.selected = self.range_from_utf16(
                &(start_utf16 + selected.start.min(inserted)
                    ..start_utf16 + selected.end.min(inserted)),
            );
        }
    }

    fn bounds_for_range(
        &mut self,
        range_utf16: Range<usize>,
        bounds: Bounds<Pixels>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<Bounds<Pixels>> {
        let line = self.last_layout.as_ref()?;
        if line.text != self.content {
            return None;
        }
        let range = self.range_from_utf16(&range_utf16);
        Some(Bounds::from_corners(
            point(
                bounds.left() + line.x_for_index(range.start) - self.scroll_x,
                bounds.top(),
            ),
            point(
                bounds.left() + line.x_for_index(range.end) - self.scroll_x,
                bounds.bottom(),
            ),
        ))
    }

    fn character_index_for_point(
        &mut self,
        point: Point<Pixels>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<usize> {
        let local = self.last_bounds?.localize(&point)?;
        let line = self.last_layout.as_ref()?;
        if line.text != self.content {
            return None;
        }
        Some(self.offset_to_utf16(line.closest_index_for_x(local.x + self.scroll_x)))
    }
}

/// `text` for a one-line field: line breaks become spaces, tabs and other control characters
/// are dropped.
fn single_line(text: &str) -> String {
    text.chars()
        .filter_map(|c| match c {
            '\r' | '\n' => Some(' '),
            c if c.is_control() => None,
            c => Some(c),
        })
        .collect()
}

/// The single-line field `id` bound to `state`, showing `placeholder` while it is empty.
pub fn field(
    id: &'static str,
    state: &Entity<InputState>,
    placeholder: impl Into<SharedString>,
    theme: &Theme,
) -> Field {
    Field {
        id,
        state: state.clone(),
        placeholder: placeholder.into(),
        colors: Colors {
            text: theme.fg.into(),
            placeholder: theme.placeholder.into(),
            selection: theme.text_selection.into(),
        },
    }
}

#[derive(Clone, Copy)]
struct Colors {
    text: Hsla,
    placeholder: Hsla,
    selection: Hsla,
}

#[derive(IntoElement)]
pub struct Field {
    id: &'static str,
    state: Entity<InputState>,
    placeholder: SharedString,
    colors: Colors,
}

impl RenderOnce for Field {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let state = &self.state;
        let focus_handle = state.read(cx).focus_handle.clone();
        div()
            .id(self.id)
            .w_full()
            .key_context(CONTEXT)
            .track_focus(&focus_handle)
            .cursor(CursorStyle::IBeam)
            .on_action(window.listener_for(state, InputState::backspace))
            .on_action(window.listener_for(state, InputState::delete))
            .on_action(window.listener_for(state, InputState::delete_word_left))
            .on_action(window.listener_for(state, InputState::delete_word_right))
            .on_action(window.listener_for(state, InputState::left))
            .on_action(window.listener_for(state, InputState::right))
            .on_action(window.listener_for(state, InputState::word_left))
            .on_action(window.listener_for(state, InputState::word_right))
            .on_action(window.listener_for(state, InputState::select_left))
            .on_action(window.listener_for(state, InputState::select_right))
            .on_action(window.listener_for(state, InputState::select_word_left))
            .on_action(window.listener_for(state, InputState::select_word_right))
            .on_action(window.listener_for(state, InputState::home))
            .on_action(window.listener_for(state, InputState::end))
            .on_action(window.listener_for(state, InputState::select_home))
            .on_action(window.listener_for(state, InputState::select_end))
            .on_action(window.listener_for(state, InputState::select_all))
            .on_action(window.listener_for(state, InputState::copy))
            .on_action(window.listener_for(state, InputState::cut))
            .on_action(window.listener_for(state, InputState::paste))
            .on_action(window.listener_for(state, InputState::undo))
            .on_action(window.listener_for(state, InputState::redo))
            .on_action(window.listener_for(state, InputState::show_character_palette))
            .on_mouse_down(
                MouseButton::Left,
                window.listener_for(state, InputState::on_mouse_down),
            )
            .on_mouse_up(
                MouseButton::Left,
                window.listener_for(state, InputState::on_mouse_up),
            )
            .on_mouse_up_out(
                MouseButton::Left,
                window.listener_for(state, InputState::on_mouse_up),
            )
            .on_mouse_move(window.listener_for(state, InputState::on_mouse_move))
            .whitespace_nowrap()
            .text_color(self.colors.text)
            .child(TextElement {
                input: self.state.clone(),
                placeholder: self.placeholder,
                colors: self.colors,
            })
    }
}

/// Draws the text, selection and caret, and hands the platform the input handler.
struct TextElement {
    input: Entity<InputState>,
    placeholder: SharedString,
    colors: Colors,
}

struct Prepaint {
    line: ShapedLine,
    selection: Option<PaintQuad>,
    caret: Option<PaintQuad>,
    scroll_x: Pixels,
}

impl Element for TextElement {
    type RequestLayoutState = ();
    type PrepaintState = Prepaint;

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        let mut style = Style::default();
        style.size.width = relative(1.).into();
        style.size.height = window.line_height().into();
        (window.request_layout(style, [], cx), ())
    }

    fn prepaint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _: &mut Self::RequestLayoutState,
        window: &mut Window,
        cx: &mut App,
    ) -> Self::PrepaintState {
        let input = self.input.read(cx);
        let style = window.text_style();
        let empty = input.content.is_empty();
        let (text, color) = if empty {
            (self.placeholder.clone(), self.colors.placeholder)
        } else {
            (input.content.clone(), self.colors.text)
        };
        let run = TextRun {
            len: text.len(),
            font: style.font(),
            color,
            background_color: None,
            underline: None,
            strikethrough: None,
        };
        let runs = match input.marked.as_ref() {
            Some(marked) if !empty => [
                TextRun {
                    len: marked.start,
                    ..run.clone()
                },
                TextRun {
                    len: marked.end - marked.start,
                    underline: Some(UnderlineStyle {
                        color: Some(run.color),
                        thickness: px(1.0),
                        wavy: false,
                    }),
                    ..run.clone()
                },
                TextRun {
                    len: text.len() - marked.end,
                    ..run
                },
            ]
            .into_iter()
            .filter(|run| run.len > 0)
            .collect(),
            _ => vec![run],
        };
        let font_size = style.font_size.to_pixels(window.rem_size());
        let line = window
            .text_system()
            .shape_line(text, font_size, &runs, None);

        // Keep the caret inside the box. A right-to-left language starts at the right edge
        // (the placeholder and a text that fits are flush right, the caret of an empty field
        // at the end of its placeholder).
        let rtl = crate::i18n::rtl();
        let caret_x = if empty {
            if rtl {
                (line.width - CARET_W).max(Pixels::ZERO)
            } else {
                Pixels::ZERO
            }
        } else {
            line.x_for_index(input.cursor())
        };
        let mut scroll_x = input.scroll_x.max(Pixels::ZERO);
        if empty || line.width <= bounds.size.width {
            scroll_x = Pixels::ZERO;
        } else if caret_x < scroll_x {
            scroll_x = caret_x;
        } else if caret_x + CARET_W > scroll_x + bounds.size.width {
            scroll_x = caret_x + CARET_W - bounds.size.width;
        }

        // Where the text starts, left of the box's edge: negative when it is pushed right.
        if rtl && line.width < bounds.size.width {
            scroll_x = line.width - bounds.size.width;
        }
        let top = bounds.top();
        let bottom = bounds.bottom();
        let left = bounds.left() - scroll_x;
        let (selection, caret) = if empty || input.selected.is_empty() {
            let caret = input.caret_on.then(|| {
                fill(
                    Bounds::new(point(left + caret_x, top), size(CARET_W, bottom - top)),
                    self.colors.text,
                )
            });
            (None, caret)
        } else {
            let selection = fill(
                Bounds::from_corners(
                    point(left + line.x_for_index(input.selected.start), top),
                    point(left + line.x_for_index(input.selected.end), bottom),
                ),
                self.colors.selection,
            );
            (Some(selection), None)
        };
        Prepaint {
            line,
            selection,
            caret,
            scroll_x,
        }
    }

    fn paint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _: &mut Self::RequestLayoutState,
        prepaint: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        let focus_handle = self.input.read(cx).focus_handle.clone();
        let focused = focus_handle.is_focused(window);
        window.handle_input(
            &focus_handle,
            ElementInputHandler::new(bounds, self.input.clone()),
            cx,
        );
        let line_height = window.line_height();
        let origin = point(bounds.left() - prepaint.scroll_x, bounds.top());
        window.with_content_mask(Some(ContentMask { bounds }), |window| {
            if let Some(selection) = prepaint.selection.take() {
                window.paint_quad(selection);
            }
            prepaint
                .line
                .paint(origin, line_height, TextAlign::Left, None, window, cx)
                .ok();
            if focused && let Some(caret) = prepaint.caret.take() {
                window.paint_quad(caret);
            }
        });

        let line = prepaint.line.clone();
        let scroll_x = prepaint.scroll_x;
        self.input.update(cx, |input, cx| {
            input.last_layout = Some(line);
            input.last_bounds = Some(bounds);
            input.scroll_x = scroll_x;
            if std::mem::take(&mut input.platform_stale) {
                window.notify_text_input_changed(&input.focus_handle);
                window.notify_text_selection_changed(&input.focus_handle);
            }
            if focused {
                input.start_blinking(window, cx);
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dialog::{self, Cancel, Confirm};
    use gpui::{Render, TestAppContext, VisualTestContext};
    use std::{cell::Cell, rc::Rc};

    /// A dialog-like root counting the Confirm and Cancel actions that reach it from the field.
    struct Host {
        input: Entity<InputState>,
        confirmed: Rc<Cell<usize>>,
        cancelled: Rc<Cell<usize>>,
    }

    impl Render for Host {
        fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            let (confirmed, cancelled) = (self.confirmed.clone(), self.cancelled.clone());
            div()
                .size_full()
                .key_context(dialog::KEY_CONTEXT)
                .on_action(move |_: &Confirm, _, _| confirmed.set(confirmed.get() + 1))
                .on_action(move |_: &Cancel, _, _| cancelled.set(cancelled.get() + 1))
                .child(field("test", &self.input, "Name", &Theme::get(cx)))
        }
    }

    struct Fixture {
        input: Entity<InputState>,
        confirmed: Rc<Cell<usize>>,
        cancelled: Rc<Cell<usize>>,
    }

    fn setup(cx: &mut TestAppContext) -> (Fixture, &mut VisualTestContext) {
        cx.update(|cx| {
            crate::theme::init(cx);
            bind_keys(cx);
            dialog::bind_keys(cx);
        });
        let confirmed = Rc::new(Cell::new(0));
        let cancelled = Rc::new(Cell::new(0));
        let (host, cx) = cx.add_window_view({
            let (confirmed, cancelled) = (confirmed.clone(), cancelled.clone());
            |_, cx| Host {
                input: cx.new(InputState::new),
                confirmed,
                cancelled,
            }
        });
        let input = host.read_with(cx, |host, _| host.input.clone());
        input.update_in(cx, |input, window, cx| {
            window.focus(&input.focus_handle, cx)
        });
        (
            Fixture {
                input,
                confirmed,
                cancelled,
            },
            cx,
        )
    }

    fn text(input: &Entity<InputState>, cx: &VisualTestContext) -> String {
        input.read_with(cx, |input, _| input.as_str().to_string())
    }

    #[gpui::test]
    fn typing_editing_and_undo(cx: &mut TestAppContext) {
        let (Fixture { input, .. }, cx) = setup(cx);
        let changes = Rc::new(Cell::new(0));
        let seen = changes.clone();
        cx.update(|_, cx| {
            cx.subscribe(&input, move |_, _: &TextChanged, _| {
                seen.set(seen.get() + 1)
            })
            .detach()
        });

        cx.simulate_input("hello world");
        assert_eq!(text(&input, cx), "hello world");
        assert_eq!(changes.get(), 11);

        cx.simulate_keystrokes("ctrl-backspace");
        assert_eq!(text(&input, cx), "hello ");
        cx.simulate_keystrokes("left left shift-home backspace");
        assert_eq!(text(&input, cx), "o ");

        cx.simulate_keystrokes("ctrl-a");
        cx.simulate_input("é🙂");
        assert_eq!(text(&input, cx), "é🙂");
        cx.simulate_keystrokes("backspace");
        assert_eq!(text(&input, cx), "é");

        cx.simulate_keystrokes("ctrl-z");
        assert_eq!(text(&input, cx), "é🙂");
        cx.simulate_keystrokes("ctrl-z ctrl-z");
        assert_eq!(text(&input, cx), "o ");
        cx.simulate_keystrokes("ctrl-shift-z");
        assert_eq!(text(&input, cx), "é");
    }

    #[gpui::test]
    fn clipboard_enter_escape_and_emplace(cx: &mut TestAppContext) {
        let (
            Fixture {
                input,
                confirmed,
                cancelled,
            },
            cx,
        ) = setup(cx);

        cx.simulate_input("name");
        cx.simulate_keystrokes("ctrl-a ctrl-x");
        assert_eq!(text(&input, cx), "");
        cx.simulate_keystrokes("ctrl-v ctrl-v");
        assert_eq!(text(&input, cx), "namename");

        // Enter confirms and Escape cancels the dialog; neither edits the text.
        cx.simulate_keystrokes("enter");
        assert_eq!((confirmed.get(), cancelled.get()), (1, 0));
        cx.simulate_keystrokes("escape");
        assert_eq!((confirmed.get(), cancelled.get()), (1, 1));
        assert_eq!(text(&input, cx), "namename");

        input.update_in(cx, |input, _, cx| input.emplace("gimp", cx));
        assert_eq!(text(&input, cx), "gimp");
        cx.simulate_input("!");
        assert_eq!(text(&input, cx), "gimp!");
    }

    #[gpui::test]
    fn one_line_only(cx: &mut TestAppContext) {
        let (Fixture { input, .. }, cx) = setup(cx);
        input.update_in(cx, |input, window, cx| {
            input.replace_text_in_range(None, "a\tb\r\nc", window, cx);
        });
        assert_eq!(text(&input, cx), "ab  c");
    }

    #[gpui::test]
    fn ime_composition_uses_utf16_offsets(cx: &mut TestAppContext) {
        let (Fixture { input, .. }, cx) = setup(cx);
        input.update_in(cx, |input, window, cx| {
            input.replace_text_in_range(None, "A🙂Z", window, cx);
            input.replace_and_mark_text_in_range(Some(1..3), "é🙂", Some(1..3), window, cx);
            assert_eq!(input.as_str(), "Aé🙂Z");
            assert_eq!(input.marked, Some(1..7));
            assert_eq!(input.selected, 3..7);

            input.replace_and_mark_text_in_range(None, "漢", Some(1..1), window, cx);
            assert_eq!(input.as_str(), "A漢Z");
            assert_eq!(input.marked, Some(1..4));
            assert_eq!(input.selected, 4..4);
            assert_eq!(input.text_length_utf16(window, cx), Some(3));
        });
    }
}
