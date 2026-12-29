//! Drawing the dialog.

use std::ops::Range;

use gpui::{
    AnyElement, AppContext, ClickEvent, Context, Div, ElementId, FontWeight, InteractiveElement,
    IntoElement, MouseButton, ObjectFit, ParentElement, Render, SharedString, Stateful,
    StatefulInteractiveElement, Styled, StyledImage, Window, div, img, prelude::FluentBuilder, px,
    uniform_list,
};
use rust_i18n::t;

use super::{
    Chooser, Complete, CompletionDown, CompletionUp, ExtendDown, ExtendFirst, ExtendLast,
    ExtendLeft, ExtendPageDown, ExtendPageUp, ExtendRight, ExtendUp, FocusLocation, LIST_CONTEXT,
    LOCATION_CONTEXT, MAX_COMPLETIONS, Menu, NewFolder, ParentFolder, Prompt, RowDown, RowFirst,
    RowLast, RowLeft, RowPageDown, RowPageUp, RowRight, RowUp, SelectAll, ToggleHidden,
};
use crate::{
    dialog::{self, Cancel, Confirm},
    input,
    portals::file_chooser::{
        listing::{self, Entry, SortKey},
        options::{ChoiceKind, Mode},
        places::{Kind as PlaceKind, Section},
    },
    theme::Theme,
    widgets::{self, HEIGHT, Kind, Mirrored, sized},
};

/// The key context of the dialog's root: the shared dialog one and ours.
const ROOT_CONTEXT: &str = "PortalDialog FileChooser";

/// Width of the size and modified columns, at 100 % text size.
const SIZE_COLUMN: f32 = 76.0;
const MODIFIED_COLUMN: f32 = 130.0;
/// The box that starts a row of the list: an icon, or a preview of the file.
const ROW_ICON: f32 = 24.0;
/// Width of the sidebar.
const SIDEBAR: f32 = 180.0;
/// What a cell of the grid takes, at 100 % text size, and the box a preview is drawn in.
const CELL_WIDTH: f32 = 112.0;
const CELL_HEIGHT: f32 = 116.0;
const CELL_PREVIEW: f32 = 72.0;
/// What the grid's width is short of the window's besides the sidebar: the dialog's padding
/// and border, the gap, the list's own padding and border, and a scroll bar.
const GRID_MARGIN: f32 = 64.0;

/// A tooltip: one line in a small box.
struct Tip(SharedString);

impl Render for Tip {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = Theme::get(cx);
        div()
            .px_2()
            .py_1()
            .rounded_md()
            .border_1()
            .border_color(t.border)
            .bg(t.surface)
            .text_color(t.fg)
            .text_sm()
            .font_family(t.font_family())
            .child(self.0.clone())
    }
}

/// A square button with an icon in it; the caller attaches `on_click`.
fn icon_button(
    id: impl Into<ElementId>,
    icon: &'static str,
    tip: String,
    active: bool,
    t: &Theme,
) -> Stateful<Div> {
    let hover = t.hover;
    let tip = SharedString::from(tip);
    div()
        .id(id)
        .flex()
        .flex_none()
        .items_center()
        .justify_center()
        .size(sized(HEIGHT))
        .rounded_md()
        .border_1()
        .border_color(if active { t.accent } else { t.border })
        .bg(t.surface)
        .cursor_pointer()
        .hover(move |s| s.bg(hover))
        .child(widgets::icon(icon, 16.0, t.fg))
        .tooltip(move |_, cx| cx.new(|_| Tip(tip.clone())).into())
}

impl Render for Chooser {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = Theme::get(cx);
        let mode = self.spec.mode;
        let main = div()
            .flex()
            .mirrored()
            .flex_1()
            .min_h_0()
            .gap_3()
            .child(self.sidebar(&t, cx))
            .child(self.file_list(window, &t, cx));

        dialog::root(&self.focus, &t)
            .relative()
            .key_context(ROOT_CONTEXT)
            .on_action(cx.listener(|this, _: &Cancel, window, cx| this.cancel(window, cx)))
            .on_action(cx.listener(|this, _: &Confirm, window, cx| this.confirm(window, cx)))
            .on_action(cx.listener(|this, _: &FocusLocation, window, cx| {
                this.start_location(None, window, cx)
            }))
            .on_action(cx.listener(|this, _: &ToggleHidden, _, cx| this.toggle_hidden(cx)))
            .on_action(cx.listener(|this, _: &ParentFolder, _, cx| this.go_up(cx)))
            .on_action(
                cx.listener(|this, _: &NewFolder, window, cx| this.toggle_new_folder(window, cx)),
            )
            .child(self.toolbar(window, &t, cx))
            .children(self.new_folder_bar(window, &t, cx))
            .child(main)
            .when(mode == Mode::Save, |d| {
                d.child(self.name_row(window, &t, cx))
            })
            .when(mode == Mode::SaveFiles, |d| d.child(self.files_note(&t)))
            .children(self.choices_row(&t, cx))
            .children(
                self.error
                    .clone()
                    .map(|e| div().flex_none().text_sm().text_color(t.error).child(e)),
            )
            .child(self.footer(&t, cx))
            .children(self.prompt_card(&t, cx))
    }
}

impl Chooser {
    // Toolbar

    fn toolbar(&mut self, window: &mut Window, t: &Theme, cx: &mut Context<Self>) -> AnyElement {
        let up = icon_button("up", "files-up", t.label("parent_folder"), false, t)
            .when(self.recent || self.dir.parent().is_none(), |b| {
                b.opacity(0.4)
            })
            .on_click(cx.listener(|this, _, _, cx| this.go_up(cx)));
        let location = if self.editing_location {
            self.location_field(window, t, cx)
        } else {
            self.path_bar(t, cx)
        };
        let edit = icon_button(
            "edit-location",
            "files-edit",
            t.label("edit_location"),
            self.editing_location,
            t,
        )
        .on_click(cx.listener(|this, _, window, cx| {
            if this.editing_location {
                this.stop_location(window, cx)
            } else {
                this.start_location(None, window, cx)
            }
        }));
        let hidden = icon_button(
            "hidden",
            if self.show_hidden {
                "files-eye"
            } else {
                "files-eye-off"
            },
            t.label("show_hidden"),
            self.show_hidden,
            t,
        )
        .on_click(cx.listener(|this, _, _, cx| this.toggle_hidden(cx)));
        let view = icon_button(
            "view",
            if self.grid {
                "files-list"
            } else {
                "files-grid"
            },
            t.label(if self.grid { "view_list" } else { "view_grid" }),
            false,
            t,
        )
        .on_click(cx.listener(|this, _, _, cx| this.toggle_grid(cx)));
        let folder = icon_button(
            "new-folder",
            "files-folder-plus",
            t.label("new_folder"),
            self.new_folder.is_some(),
            t,
        )
        .when(self.recent, |b| b.opacity(0.4))
        .on_click(cx.listener(|this, _, window, cx| this.toggle_new_folder(window, cx)));
        div()
            .flex()
            .mirrored()
            .flex_none()
            .items_center()
            .gap_2()
            .child(up)
            .child(location)
            .child(edit)
            .child(hidden)
            .child(view)
            .child(folder)
            .into_any_element()
    }

    /// The folder as clickable parts, the last one always in view.
    fn path_bar(&self, t: &Theme, cx: &mut Context<Self>) -> AnyElement {
        if self.recent {
            return widgets::field_frame(false, t)
                .flex_1()
                .min_w_0()
                .gap_2()
                .child(widgets::icon(PlaceKind::Recent.icon(), 14.0, t.muted))
                .child(
                    div()
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(t.fg)
                        .child(t.label("recent")),
                )
                .into_any_element();
        }
        let mut parts: Vec<_> = self.dir.ancestors().collect();
        parts.reverse();
        let last = parts.len().saturating_sub(1);
        let hover = t.hover;
        let mut bar = widgets::field_frame(false, t)
            .flex_1()
            .min_w_0()
            .overflow_hidden()
            .gap_0()
            // Laid out from the end, so what does not fit is cut off at the start: the left
            // in a left-to-right language and, with the root at the right, the right in
            // Arabic, Hebrew and Persian.
            .when(crate::i18n::rtl(), |bar| bar.flex_row())
            .when(!crate::i18n::rtl(), |bar| bar.flex_row_reverse());
        for (i, path) in parts.into_iter().enumerate().rev() {
            let label: SharedString = match path.file_name() {
                Some(name) => name.to_string_lossy().into_owned().into(),
                None => "/".into(),
            };
            let target = path.to_path_buf();
            bar = bar.child(
                div()
                    .id(("crumb", i))
                    .flex_none()
                    .px_1()
                    .rounded_sm()
                    .whitespace_nowrap()
                    .cursor_pointer()
                    .text_color(if i == last { t.fg } else { t.muted })
                    .when(i == last, |d| d.font_weight(FontWeight::MEDIUM))
                    // Pushes the crumbs to the right while they fit; once they do not it
                    // gives way and the root is what is cut off.
                    .when(i == last && crate::i18n::rtl(), |d| d.ml_auto())
                    .hover(move |s| s.bg(hover))
                    .child(label)
                    .on_click(cx.listener(move |this, _, _, cx| this.navigate(target.clone(), cx))),
            );
            if i > 0 {
                bar = bar.child(widgets::icon_dir("files-chevron-right", 12.0, t.muted));
            }
        }
        bar.into_any_element()
    }

    /// The location entry with the list of completions under it.
    fn location_field(&self, window: &mut Window, t: &Theme, cx: &mut Context<Self>) -> AnyElement {
        let focused = input::focus_handle(&self.location, cx).is_focused(window);
        let below = window.rem_size() * (HEIGHT / 16.0 + 0.25);
        div()
            .relative()
            .flex_1()
            .min_w_0()
            .key_context(LOCATION_CONTEXT)
            .on_action(cx.listener(|this, _: &Complete, _, cx| this.complete(cx)))
            .on_action(cx.listener(|this, _: &CompletionUp, _, cx| this.step_completion(-1, cx)))
            .on_action(cx.listener(|this, _: &CompletionDown, _, cx| this.step_completion(1, cx)))
            .child(widgets::field_frame(focused, t).child(input::field(
                "location",
                &self.location,
                t.label("location_placeholder"),
                t,
            )))
            .when(!self.completions.is_empty(), |d| {
                d.child(widgets::popover(
                    self.completion_list(t, cx),
                    widgets::Opens::Below,
                    below,
                ))
            })
            .into_any_element()
    }

    fn completion_list(&self, t: &Theme, cx: &mut Context<Self>) -> Div {
        div()
            .occlude()
            .flex()
            .flex_col()
            .min_w(sized(340.0))
            .max_w(sized(640.0))
            .py_1()
            .rounded_md()
            .border_1()
            .border_color(t.border)
            .bg(t.surface)
            .shadow_lg()
            .children(
                self.completions
                    .iter()
                    .take(MAX_COMPLETIONS)
                    .enumerate()
                    .map(|(i, c)| {
                        let selected = self.completion_ix == Some(i);
                        widgets::row(("completion", i), selected, t)
                            .child(widgets::icon(
                                if c.is_dir {
                                    "files-folder"
                                } else {
                                    "files-file"
                                },
                                14.0,
                                t.muted,
                            ))
                            .child(div().truncate().text_color(t.fg).child(c.label.clone()))
                            .on_click(
                                cx.listener(move |this, _, _, cx| this.apply_completion(i, cx)),
                            )
                    }),
            )
    }

    fn new_folder_bar(
        &self,
        window: &mut Window,
        t: &Theme,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let field = self.new_folder.as_ref()?;
        let focused = input::focus_handle(field, cx).is_focused(window);
        let ready = !input::text(field, cx).trim().is_empty();
        Some(
            div()
                .flex()
                .mirrored()
                .flex_none()
                .items_center()
                .gap_2()
                .child(widgets::icon("files-folder-plus", 16.0, t.muted))
                .child(
                    div()
                        .flex_1()
                        .child(widgets::field_frame(focused, t).child(input::field(
                            "new-folder-name",
                            field,
                            t.label("folder_name"),
                            t,
                        ))),
                )
                .child(
                    widgets::button(
                        "create-folder",
                        t.label("create"),
                        Kind::Secondary,
                        !ready,
                        t,
                    )
                    .when(ready, |b| {
                        b.on_click(cx.listener(|this, _, _, cx| this.create_folder(cx)))
                    }),
                )
                .into_any_element(),
        )
    }

    // Sidebar and list

    fn sidebar(&self, t: &Theme, cx: &mut Context<Self>) -> AnyElement {
        let mut column = div()
            .id("places")
            .flex()
            .flex_col()
            .flex_none()
            .gap_1()
            .w(sized(SIDEBAR))
            .overflow_y_scroll();
        let mut section = None;
        for (i, place) in self.places.iter().enumerate() {
            if section != Some(place.section) {
                let heading = match place.section {
                    Section::Places => None,
                    Section::Bookmarks => Some(t.label("section_bookmarks")),
                    Section::Devices => Some(t.label("section_devices")),
                };
                if let Some(heading) = heading {
                    column = column.child(div().px_3().pt_2().child(widgets::label(heading, t)));
                }
                section = Some(place.section);
            }
            let recent = place.kind == PlaceKind::Recent;
            let active = if recent {
                self.recent
            } else {
                !self.recent && self.dir == place.path
            };
            let target = place.path.clone();
            column = column.child(
                widgets::row(("place", i), active, t)
                    .child(widgets::icon(place.kind.icon(), 16.0, t.muted))
                    .child(
                        div()
                            .min_w_0()
                            .truncate()
                            .text_color(t.fg)
                            .child(place.name.clone()),
                    )
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if recent {
                            this.show_recent(cx)
                        } else {
                            this.navigate(target.clone(), cx)
                        }
                    })),
            );
        }
        column.into_any_element()
    }

    fn file_list(&mut self, window: &mut Window, t: &Theme, cx: &mut Context<Self>) -> AnyElement {
        // The grid fits as many cells as the window is wide, a line to each list item.
        let rem = window.rem_size();
        let room = window.viewport_size().width - rem * (SIDEBAR / 16.0) - px(GRID_MARGIN);
        self.columns = ((f32::from(room) / f32::from(rem * (CELL_WIDTH / 16.0))) as usize).max(1);
        let columns = self.columns;
        let body: AnyElement = if self.rows.is_empty() {
            let text = if let Some(reason) = &self.read_error {
                t!("file_chooser.read_failed", reason = reason).into_owned()
            } else if self.loading {
                t.label("loading")
            } else if self.recent {
                t.label("empty_recent")
            } else {
                t.label("empty")
            };
            div()
                .flex()
                .flex_1()
                .items_center()
                .justify_center()
                .child(widgets::note(text, t))
                .into_any_element()
        } else {
            div()
                .flex_1()
                .min_h_0()
                .child(
                    uniform_list(
                        "files",
                        if self.grid {
                            self.rows.len().div_ceil(columns)
                        } else {
                            self.rows.len()
                        },
                        cx.processor(|this, range: Range<usize>, window, cx| {
                            range
                                .map(|item| {
                                    if this.grid {
                                        this.grid_line(item, window, cx)
                                    } else {
                                        this.file_row(item, window, cx)
                                    }
                                })
                                .collect::<Vec<_>>()
                        }),
                    )
                    .track_scroll(&self.scroll)
                    .size_full(),
                )
                .into_any_element()
        };
        widgets::list_box(t)
            .id("file-list")
            .key_context(LIST_CONTEXT)
            .track_focus(&self.list_focus)
            .flex_1()
            .min_w_0()
            .flex()
            .flex_col()
            .on_action(
                cx.listener(|this, _: &RowUp, _, cx| {
                    this.move_cursor(-this.line_step(), false, cx)
                }),
            )
            .on_action(
                cx.listener(|this, _: &RowDown, _, cx| {
                    this.move_cursor(this.line_step(), false, cx)
                }),
            )
            .on_action(cx.listener(|this, _: &RowLeft, _, cx| this.move_sideways(false, false, cx)))
            .on_action(cx.listener(|this, _: &RowRight, _, cx| this.move_sideways(true, false, cx)))
            .on_action(
                cx.listener(|this, _: &ExtendLeft, _, cx| this.move_sideways(false, true, cx)),
            )
            .on_action(
                cx.listener(|this, _: &ExtendRight, _, cx| this.move_sideways(true, true, cx)),
            )
            .on_action(cx.listener(|this, _: &RowPageUp, _, cx| {
                this.move_cursor(-this.page_step(), false, cx)
            }))
            .on_action(cx.listener(|this, _: &RowPageDown, _, cx| {
                this.move_cursor(this.page_step(), false, cx)
            }))
            .on_action(
                cx.listener(|this, _: &RowFirst, _, cx| {
                    this.move_cursor(isize::MIN / 2, false, cx)
                }),
            )
            .on_action(
                cx.listener(|this, _: &RowLast, _, cx| this.move_cursor(isize::MAX / 2, false, cx)),
            )
            .on_action(cx.listener(|this, _: &ExtendUp, _, cx| {
                this.move_cursor(-this.line_step(), true, cx)
            }))
            .on_action(cx.listener(|this, _: &ExtendDown, _, cx| {
                this.move_cursor(this.line_step(), true, cx)
            }))
            .on_action(cx.listener(|this, _: &ExtendPageUp, _, cx| {
                this.move_cursor(-this.page_step(), true, cx)
            }))
            .on_action(cx.listener(|this, _: &ExtendPageDown, _, cx| {
                this.move_cursor(this.page_step(), true, cx)
            }))
            .on_action(cx.listener(|this, _: &ExtendFirst, _, cx| {
                this.move_cursor(isize::MIN / 2, true, cx)
            }))
            .on_action(
                cx.listener(|this, _: &ExtendLast, _, cx| {
                    this.move_cursor(isize::MAX / 2, true, cx)
                }),
            )
            .on_action(cx.listener(|this, _: &SelectAll, _, cx| this.select_all(cx)))
            .on_key_down(cx.listener(|this, event: &gpui::KeyDownEvent, window, cx| {
                let keystroke = &event.keystroke;
                let m = keystroke.modifiers;
                if m.control || m.alt || m.platform {
                    return;
                }
                if let Some(text) = keystroke.key_char.as_deref()
                    && !text.is_empty()
                    && text.chars().all(|c| !c.is_control())
                {
                    this.type_ahead(text, window, cx);
                }
            }))
            .when(!self.grid, |list| list.child(self.list_header(t, cx)))
            .child(body)
            .into_any_element()
    }

    fn list_header(&self, t: &Theme, cx: &mut Context<Self>) -> AnyElement {
        let cell = |key: SortKey, label: String, i: usize, cx: &mut Context<Self>| {
            let active = self.sort == key;
            div()
                .id(("sort", i))
                .flex()
                .mirrored()
                .items_center()
                .gap_1()
                .cursor_pointer()
                .text_color(if active { t.fg } else { t.muted })
                .child(label)
                .when(active, |d| {
                    d.child(widgets::icon(
                        if self.ascending {
                            "files-chevron-up"
                        } else {
                            "files-chevron-down"
                        },
                        12.0,
                        t.fg,
                    ))
                })
                .on_click(cx.listener(move |this, _, _, cx| this.sort_by(key, cx)))
        };
        widgets::small(div())
            .flex()
            .mirrored()
            .flex_none()
            .items_center()
            .gap_3()
            .px_3()
            .pb_1()
            .mb_1()
            .border_b_1()
            .border_color(t.border)
            // Room for the icon that starts each row.
            .child(div().w(px(ROW_ICON)).flex_none())
            .child(
                cell(SortKey::Name, t.label("column_name"), 0, cx)
                    .flex_1()
                    .min_w_0(),
            )
            .child(
                cell(SortKey::Size, t.label("column_size"), 1, cx)
                    .w(sized(SIZE_COLUMN))
                    .flex_none()
                    .justify_trailing(),
            )
            .child(
                cell(SortKey::Modified, t.label("column_modified"), 2, cx)
                    .w(sized(MODIFIED_COLUMN))
                    .flex_none(),
            )
            .into_any_element()
    }

    /// The icon of `entry`, or its preview when there is one: `size` pixels square.
    fn visual(
        &mut self,
        entry: &Entry,
        size: f32,
        muted: gpui::Rgba,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        if let Some(preview) = self.thumbnail(entry, window, cx) {
            return img(preview)
                .size(px(size))
                .flex_none()
                .object_fit(ObjectFit::Contain)
                .into_any_element();
        }
        match self.icon_for(&entry.mime, window, cx) {
            Some(path) => img(path)
                .size(px(size.min(48.0)))
                .flex_none()
                .object_fit(ObjectFit::Contain)
                .into_any_element(),
            None => widgets::icon(
                if entry.is_dir {
                    "files-folder"
                } else {
                    "files-file"
                },
                size.min(48.0) * 0.8,
                muted,
            )
            .into_any_element(),
        }
    }

    fn file_row(&mut self, row: usize, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let t = Theme::get(cx);
        let entry = self.entry(row).clone();
        let selected = self.selected.contains(&entry.name);
        let enabled = self.enabled(&entry);
        let faded = entry.hidden || !enabled;
        let (fg, muted) = (if faded { t.muted } else { t.fg }, t.muted);
        let icon = div()
            .flex()
            .flex_none()
            .items_center()
            .justify_center()
            .size(px(ROW_ICON))
            .child(self.visual(&entry, ROW_ICON, muted, window, cx));
        // uniform_list sizes its items to their content; the columns line up only at full width.
        widgets::row(("file", row), selected, &t)
            .w_full()
            .child(icon)
            .child(
                div()
                    .flex()
                    .mirrored()
                    .items_baseline()
                    .gap_2()
                    .flex_1()
                    .min_w_0()
                    .child(
                        div()
                            .flex_none()
                            .max_w_full()
                            .truncate()
                            .text_color(fg)
                            .child(entry.label.clone()),
                    )
                    // Recent files come from many folders: say which.
                    .children(entry.recent.as_ref().map(|recent| {
                        widgets::small(div())
                            .min_w_0()
                            .truncate()
                            .text_color(muted)
                            .child(recent.folder.clone())
                    })),
            )
            .child(
                widgets::small(div())
                    .w(sized(SIZE_COLUMN))
                    .flex_none()
                    .text_end()
                    .text_color(muted)
                    .child(if entry.is_dir {
                        String::new()
                    } else {
                        listing::format_size(entry.size)
                    }),
            )
            .child(
                widgets::small(div())
                    .w(sized(MODIFIED_COLUMN))
                    .flex_none()
                    .whitespace_nowrap()
                    .text_color(muted)
                    .child(listing::format_modified(entry.shown_time())),
            )
            .on_click(cx.listener(move |this, event: &ClickEvent, window, cx| {
                this.click_row(row, event.modifiers(), window, cx);
                if event.click_count() >= 2 {
                    this.activate_row(row, window, cx);
                }
            }))
            .into_any_element()
    }

    /// One line of the grid: the files from `line * columns` on.
    fn grid_line(
        &mut self,
        line: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let first = line * self.columns;
        let last = (first + self.columns).min(self.rows.len());
        let cells: Vec<AnyElement> = (first..last)
            .map(|row| self.grid_cell(row, window, cx))
            .collect();
        div()
            .flex()
            .mirrored()
            .w_full()
            .h(sized(CELL_HEIGHT))
            .children(cells)
            .into_any_element()
    }

    /// A file of the grid: its preview with the name under it.
    fn grid_cell(&mut self, row: usize, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let t = Theme::get(cx);
        let entry = self.entry(row).clone();
        let selected = self.selected.contains(&entry.name);
        let faded = entry.hidden || !self.enabled(&entry);
        let (hover, pressed) = (t.hover, t.active);
        let scale = f32::from(window.rem_size()) / 16.0;
        div()
            .id(("file", row))
            .flex()
            .flex_col()
            .flex_none()
            .items_center()
            .gap_1()
            .p_1()
            .w(sized(CELL_WIDTH))
            .h(sized(CELL_HEIGHT))
            .rounded_sm()
            .cursor_pointer()
            .when(selected, |d| d.bg(t.active))
            .when(!selected, move |d| {
                d.hover(move |s| s.bg(hover)).active(move |s| s.bg(pressed))
            })
            .child(
                div()
                    .flex()
                    .flex_none()
                    .items_center()
                    .justify_center()
                    .size(sized(CELL_PREVIEW))
                    .child(self.visual(&entry, CELL_PREVIEW * scale, t.muted, window, cx)),
            )
            .child(
                widgets::small(div())
                    .w_full()
                    .overflow_hidden()
                    .line_clamp(2)
                    .text_center()
                    .text_color(if faded { t.muted } else { t.fg })
                    .child(entry.label.clone()),
            )
            .on_click(cx.listener(move |this, event: &ClickEvent, window, cx| {
                this.click_row(row, event.modifiers(), window, cx);
                if event.click_count() >= 2 {
                    this.activate_row(row, window, cx);
                }
            }))
            .into_any_element()
    }

    // Below the list

    fn name_row(&self, window: &mut Window, t: &Theme, cx: &mut Context<Self>) -> AnyElement {
        let focused = input::focus_handle(&self.name, cx).is_focused(window);
        div()
            .flex()
            .mirrored()
            .flex_none()
            .items_center()
            .gap_2()
            .child(div().flex_none().child(widgets::label(t.label("name"), t)))
            .child(
                div()
                    .flex_1()
                    .child(widgets::field_frame(focused, t).child(input::field(
                        "name",
                        &self.name,
                        t.label("name"),
                        t,
                    ))),
            )
            .into_any_element()
    }

    /// What `SaveFiles` is about to save, so the folder is picked knowing for what.
    fn files_note(&self, t: &Theme) -> AnyElement {
        const SHOWN: usize = 4;
        let names = self
            .spec
            .files
            .iter()
            .take(SHOWN)
            .map(|name| name.to_string_lossy())
            .collect::<Vec<_>>()
            .join(", ");
        let more = self.spec.files.len().saturating_sub(SHOWN);
        let text = if more == 0 {
            t!("file_chooser.saving_files", names = names)
        } else {
            t!(
                "file_chooser.saving_files_more",
                names = names,
                count = more
            )
        };
        div()
            .flex_none()
            .truncate()
            .child(widgets::note(text.into_owned(), t))
            .into_any_element()
    }

    /// The app's own controls: a combo box or a check box each.
    fn choices_row(&self, t: &Theme, cx: &mut Context<Self>) -> Option<AnyElement> {
        if self.choices.is_empty() {
            return None;
        }
        let items: Vec<AnyElement> = self
            .choices
            .iter()
            .enumerate()
            .map(|(i, choice)| match &choice.kind {
                ChoiceKind::Combo { options, selected } => div()
                    .flex()
                    .mirrored()
                    .items_center()
                    .gap_2()
                    .child(widgets::label(choice.label.clone(), t))
                    .child(self.dropdown(
                        ("choice", i),
                        Menu::Choice(i),
                        options.iter().map(|(_, l)| l.clone().into()).collect(),
                        *selected,
                        t,
                        cx,
                    ))
                    .into_any_element(),
                ChoiceKind::Boolean(on) => self
                    .check(("choice-box", i), *on, choice.label.clone(), t)
                    .on_click(cx.listener(move |this, _, _, cx| this.toggle_choice(i, cx)))
                    .into_any_element(),
            })
            .collect();
        Some(
            div()
                .flex()
                .mirrored()
                .flex_none()
                .flex_wrap()
                .items_center()
                .gap_x_4()
                .gap_y_2()
                .children(items)
                .into_any_element(),
        )
    }

    /// A check box with its label, both clickable.
    fn check(&self, id: impl Into<ElementId>, on: bool, label: String, t: &Theme) -> Stateful<Div> {
        div()
            .id(id)
            .flex()
            .mirrored()
            .items_center()
            .gap_2()
            .cursor_pointer()
            .child(widgets::checkbox("box", on, t))
            .child(div().text_sm().text_color(t.fg).child(label))
    }

    fn footer(&self, t: &Theme, cx: &mut Context<Self>) -> AnyElement {
        let mode = self.spec.mode;
        let label = self
            .spec
            .accept_label
            .clone()
            .unwrap_or_else(|| match mode {
                Mode::Open {
                    directory: false, ..
                } => t.label("open"),
                Mode::Open {
                    directory: true, ..
                } => t.label("select"),
                Mode::Save | Mode::SaveFiles => t.label("save"),
            });
        let can_accept = self.can_accept(cx);
        let filters: Vec<SharedString> = self
            .spec
            .filters
            .iter()
            .map(|f| f.name.clone().into())
            .collect();
        dialog::footer(t)
            .child(div().flex_1().flex().items_center().when(
                matches!(mode, Mode::Open { .. }),
                |d| {
                    d.child(
                        self.check("read-only", self.read_only, t.label("read_only"), t)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.read_only = !this.read_only;
                                cx.notify();
                            })),
                    )
                },
            ))
            .when(!filters.is_empty(), |f| {
                f.child(self.dropdown("filter", Menu::Filter, filters, self.filter, t, cx))
            })
            .child(
                widgets::button(
                    "cancel",
                    t!("common.cancel").into_owned(),
                    Kind::Secondary,
                    false,
                    t,
                )
                .on_click(cx.listener(|this, _, window, _| this.reply.cancel(window))),
            )
            .child(
                widgets::button("accept", label, Kind::Primary, !can_accept, t)
                    .when(can_accept, |b| {
                        b.on_click(cx.listener(|this, _, window, cx| this.accept(window, cx)))
                    }),
            )
            .into_any_element()
    }

    /// A button showing the chosen item that opens the list of them above it.
    fn dropdown(
        &self,
        id: impl Into<ElementId>,
        menu: Menu,
        items: Vec<SharedString>,
        selected: usize,
        t: &Theme,
        cx: &mut Context<Self>,
    ) -> Div {
        let id: ElementId = id.into();
        let open = self.menu == Some(menu);
        let hover = t.hover;
        let label = items.get(selected).cloned().unwrap_or_default();
        let button = div()
            .id(id.clone())
            .flex()
            .mirrored()
            .items_center()
            .gap(sized(6.0))
            .h(sized(HEIGHT))
            .px_2()
            .rounded_md()
            .border_1()
            .border_color(if open { t.accent } else { t.border })
            .bg(t.surface)
            .text_sm()
            .cursor_pointer()
            .hover(move |s| s.bg(hover))
            .child(
                div()
                    .max_w(sized(280.0))
                    .truncate()
                    .whitespace_nowrap()
                    .child(label),
            )
            .child(widgets::icon("files-chevron-down", 14.0, t.muted))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, _, _, cx| this.toggle_menu(menu, cx)),
            );
        div().relative().flex_none().child(button).when(open, |d| {
            d.child(widgets::popover(
                self.menu_list(id, menu, &items, selected, t, cx),
                widgets::Opens::Above,
                px(-4.),
            ))
        })
    }

    fn menu_list(
        &self,
        id: ElementId,
        menu: Menu,
        items: &[SharedString],
        selected: usize,
        t: &Theme,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        div()
            .id(SharedString::from(format!("{id}-menu")))
            .occlude()
            .flex()
            .flex_col()
            .min_w(sized(200.0))
            .max_h(sized(320.0))
            .overflow_y_scroll()
            .py_1()
            .rounded_md()
            .border_1()
            .border_color(t.border)
            .bg(t.surface)
            .shadow_lg()
            .on_mouse_down_out(cx.listener(|this, _, _, cx| this.close_menu(cx)))
            .children(items.iter().cloned().enumerate().map(|(i, text)| {
                widgets::row(
                    (SharedString::from(format!("{id}-{i}")), i),
                    i == selected,
                    t,
                )
                .child(
                    div()
                        .truncate()
                        .whitespace_nowrap()
                        .text_color(t.fg)
                        .child(text),
                )
                .on_click(cx.listener(move |this, _, _, cx| this.pick(menu, i, cx)))
            }))
    }

    // The overwrite question

    fn prompt_card(&self, t: &Theme, cx: &mut Context<Self>) -> Option<AnyElement> {
        let prompt = self.prompt.as_ref()?;
        let folder_name = |p: &std::path::Path| {
            p.file_name()
                .map_or_else(|| "/".to_owned(), |n| n.to_string_lossy().into_owned())
        };
        let (title, detail, many) = match prompt {
            Prompt::Replace(path) => {
                let name = folder_name(path);
                let folder = path.parent().map(folder_name).unwrap_or_default();
                (
                    t!("file_chooser.replace_title", name = name),
                    t!("file_chooser.replace_detail", folder = folder),
                    false,
                )
            }
            Prompt::ReplaceMany { folder, existing } => {
                let names = existing
                    .iter()
                    .take(5)
                    .map(|name| name.to_string_lossy())
                    .collect::<Vec<_>>()
                    .join(", ");
                let names = if existing.len() > 5 {
                    format!("{names}…")
                } else {
                    names
                };
                (
                    t!("file_chooser.replace_many_title"),
                    t!(
                        "file_chooser.replace_many_detail",
                        folder = folder_name(folder),
                        names = names
                    ),
                    true,
                )
            }
        };
        let card = div()
            .flex()
            .flex_col()
            .gap_3()
            .p_4()
            .w(sized(440.0))
            .max_w_full()
            .rounded_lg()
            .border_1()
            .border_color(t.border)
            .bg(t.bg)
            .shadow_lg()
            .child(div().text_lg().text_color(t.fg).child(title.into_owned()))
            .child(div().text_color(t.muted).child(detail.into_owned()))
            .child(
                dialog::footer(t)
                    .child(
                        widgets::button(
                            "prompt-cancel",
                            t!("common.cancel").into_owned(),
                            Kind::Secondary,
                            false,
                            t,
                        )
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.prompt = None;
                            cx.notify();
                        })),
                    )
                    .when(many, |f| {
                        f.child(
                            widgets::button(
                                "keep-both",
                                t.label("keep_both"),
                                Kind::Secondary,
                                false,
                                t,
                            )
                            .on_click(cx.listener(
                                |this, _, window, cx| this.answer_prompt(true, window, cx),
                            )),
                        )
                    })
                    .child(
                        widgets::button("replace", t.label("replace"), Kind::Danger, false, t)
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.answer_prompt(false, window, cx)
                            })),
                    ),
            );
        Some(
            div()
                .absolute()
                .inset_0()
                .flex()
                .items_center()
                .justify_center()
                .p_4()
                .bg(gpui::black().opacity(0.45))
                .occlude()
                .child(card)
                .into_any_element(),
        )
    }
}

/// `t.label("open")` for the dialog's own strings, by key under `file_chooser`.
trait Labels {
    fn label(&self, key: &str) -> String;
}

impl Labels for Theme {
    fn label(&self, key: &str) -> String {
        let key = format!("file_chooser.{key}");
        t!(&key).into_owned()
    }
}
