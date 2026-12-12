//! The window picker of the "window" screenshot where the compositor has no picker of its own:
//! a dialog listing the windows `ext-foreign-toplevel-list-v1` knows, like the window tab of
//! the screen cast dialog. Double click or Enter on a selected row takes it.

use std::{io, path::PathBuf};

use gpui::{
    ClickEvent, Context, FocusHandle, InteractiveElement, IntoElement, ParentElement, Render,
    ScrollHandle, StatefulInteractiveElement, Styled, Window, div, prelude::FluentBuilder,
};

use crate::{
    bridge::{Ui, unblock},
    capture::Toplevel,
    desktop,
    dialog::{self, Cancel, Confirm, Reply},
    theme::Theme,
    widgets::{self, Kind},
};

/// One row: a window with the name and icon of its application.
struct Item {
    identifier: String,
    title: String,
    app_name: String,
    icon: Option<PathBuf>,
}

/// The rows for `toplevels`, in the order the compositor lists them. Reads the desktop files:
/// blocking.
fn items(toplevels: Vec<Toplevel>) -> Vec<Item> {
    toplevels
        .into_iter()
        .map(|window| {
            let app = desktop::app_info(&window.app_id);
            Item {
                identifier: window.identifier,
                title: if window.title.is_empty() {
                    app.name.clone()
                } else {
                    window.title
                },
                app_name: app.name,
                icon: app.icon,
            }
        })
        .collect()
}

/// Asks the user for one of `toplevels`, in a dialog that is a child of `parent_window`;
/// returns its identifier. `None` when they cancelled or the request was closed. An error
/// when the dialog could not be opened.
pub async fn pick(
    ui: &Ui,
    parent_window: &str,
    toplevels: Vec<Toplevel>,
    requester: Option<String>,
) -> io::Result<Option<String>> {
    let items = unblock(move || items(toplevels)).await;
    let picked = dialog::show(
        ui,
        dialog::Options::new(
            rust_i18n::t!("screenshot.pick_window_title").into_owned(),
            420.0,
            460.0,
        )
        .parent(parent_window),
        move |reply, window, cx| Picker::new(items, requester, reply, window, cx),
    )
    .await;
    Ok(picked?)
}

struct Picker {
    focus: FocusHandle,
    items: Vec<Item>,
    requester: Option<String>,
    selected: Option<usize>,
    scroll: ScrollHandle,
    reply: Reply<String>,
}

impl Picker {
    fn new(
        items: Vec<Item>,
        requester: Option<String>,
        reply: Reply<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let focus = cx.focus_handle();
        window.focus(&focus, cx);
        Self {
            focus,
            items,
            requester,
            selected: None,
            scroll: ScrollHandle::new(),
            reply,
        }
    }

    fn confirm(&mut self, window: &mut Window) {
        if let Some(item) = self.selected.and_then(|i| self.items.get(i)) {
            self.reply.send(item.identifier.clone(), window);
        }
    }
}

impl Render for Picker {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = Theme::get(cx);
        let subtitle = match &self.requester {
            Some(name) => rust_i18n::t!("screenshot.pick_window_subtitle_app", app = name),
            None => rust_i18n::t!("screenshot.pick_window_subtitle"),
        }
        .into_owned();

        let rows = div()
            .id("windows")
            .flex()
            .flex_col()
            .gap_1()
            .px_1()
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .track_scroll(&self.scroll)
            .children(self.items.iter().enumerate().map(|(index, item)| {
                let selected = self.selected == Some(index);
                widgets::row(("window", index), selected, &t)
                    .child(widgets::app_icon(
                        item.icon.clone(),
                        &item.app_name,
                        32.0,
                        &t,
                    ))
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .min_w_0()
                            .child(
                                div()
                                    .text_sm()
                                    .text_color(widgets::row_fg(selected, &t))
                                    .truncate()
                                    .child(item.title.clone()),
                            )
                            .child(
                                div()
                                    .map(widgets::small)
                                    .text_color(widgets::row_muted(selected, &t))
                                    .truncate()
                                    .child(item.app_name.clone()),
                            ),
                    )
                    .on_click(cx.listener(move |this, event: &ClickEvent, window, cx| {
                        this.selected = Some(index);
                        if event.click_count() >= 2 {
                            this.confirm(window);
                        }
                        cx.notify();
                    }))
            }))
            .when(self.items.is_empty(), |list| {
                list.child(div().flex().flex_1().items_center().justify_center().child(
                    widgets::note(rust_i18n::t!("screenshot.no_windows").into_owned(), &t),
                ))
            });

        dialog::root(&self.focus, &t)
            .on_action(cx.listener(|this, _: &Cancel, window, _| this.reply.cancel(window)))
            .on_action(cx.listener(|this, _: &Confirm, window, _| this.confirm(window)))
            .child(dialog::header(
                Some(widgets::icon("screenshot-camera", 28.0, t.accent).into_any_element()),
                rust_i18n::t!("screenshot.pick_window_title").into_owned(),
                Some(subtitle.into()),
                &t,
            ))
            .child(
                dialog::body().child(
                    widgets::list_box(&t)
                        .flex()
                        .flex_col()
                        .flex_1()
                        .min_h_0()
                        .child(rows),
                ),
            )
            .child(
                dialog::footer(&t)
                    .child(
                        widgets::button(
                            "cancel",
                            rust_i18n::t!("common.cancel").into_owned(),
                            Kind::Secondary,
                            false,
                            &t,
                        )
                        .on_click(cx.listener(|this, _, window, _| this.reply.cancel(window))),
                    )
                    .child(
                        widgets::button(
                            "select",
                            rust_i18n::t!("screenshot.select").into_owned(),
                            Kind::Primary,
                            self.selected.is_none(),
                            &t,
                        )
                        .on_click(cx.listener(|this, _, window, _| this.confirm(window))),
                    ),
            )
    }
}
