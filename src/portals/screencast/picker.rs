//! The dialog that asks what to share: a list of the monitors and windows the backend's
//! inventory found, in the tabs the request's source types call for, with the device
//! permissions of a remote-desktop session above it.

use std::path::PathBuf;

use gpui::{
    App, Context, Div, FocusHandle, InteractiveElement, IntoElement, KeyBinding, ParentElement,
    Render, ScrollHandle, SharedString, Stateful, StatefulInteractiveElement, Styled, Window,
    actions, div, prelude::FluentBuilder, px,
};

use super::{MONITOR, Monitor, Source, Toplevel, VIRTUAL, WINDOW};
use crate::{
    desktop,
    dialog::{self, Cancel, Confirm, Reply},
    portals::remote_desktop::{KEYBOARD, POINTER},
    theme::Theme,
    widgets::{self, Kind},
};

actions!(screencast, [SelectPrevious, SelectNext, Toggle]);

/// One context string: a second `key_context()` call would replace the dialog root's.
const KEY_CONTEXT: &str = "PortalDialog ScreenCast";
/// The part of the context that the picker's own key bindings match.
const BINDINGS: &str = "ScreenCast";

/// Binds the picker's keys; call once at startup.
pub(super) fn bind_keys(cx: &mut App) {
    cx.bind_keys([
        KeyBinding::new("up", SelectPrevious, Some(BINDINGS)),
        KeyBinding::new("down", SelectNext, Some(BINDINGS)),
        KeyBinding::new("space", Toggle, Some(BINDINGS)),
    ]);
}

/// One row of the picker.
#[derive(Clone)]
pub(super) struct Item {
    source: Source,
    title: String,
    detail: Option<String>,
    /// The app's icon, for windows.
    icon: Option<PathBuf>,
    /// The app's name, for the placeholder icon.
    app_name: String,
}

/// The rows to offer: monitors, then a virtual monitor, then windows.
pub(super) fn items(monitors: &[Monitor], windows: &[Toplevel], types: u32) -> Vec<Item> {
    let mut items = Vec::new();
    if types & MONITOR != 0 {
        items.extend(monitors.iter().map(|m| Item {
            source: Source::Monitor(m.clone()),
            title: m.name.clone(),
            detail: Some(m.detail.clone()),
            icon: None,
            app_name: String::new(),
        }));
    }
    if types & VIRTUAL != 0 {
        items.push(Item {
            source: Source::Virtual,
            title: rust_i18n::t!("screencast.virtual_title").into_owned(),
            detail: Some(rust_i18n::t!("screencast.virtual_detail").into_owned()),
            icon: None,
            app_name: String::new(),
        });
    }
    if types & WINDOW != 0 {
        items.extend(windows.iter().map(|w| {
            let app = desktop::app_info(&w.app_id);
            Item {
                source: Source::Window(w.clone()),
                title: if w.title.is_empty() {
                    app.name.clone()
                } else {
                    w.title.clone()
                },
                detail: Some(app.name.clone()),
                icon: app.icon,
                app_name: app.name,
            }
        }));
    }
    items
}

pub(super) struct Spec {
    pub(super) items: Vec<Item>,
    /// Source types the app may pick from; 0 when it wants none.
    pub(super) types: u32,
    pub(super) multiple: bool,
    /// Device types the app wants to control; 0 for a plain screen cast.
    pub(super) devices: u32,
    /// Whether to ask about sharing the clipboard.
    pub(super) clipboard: bool,
    pub(super) can_remember: bool,
    pub(super) requester: Option<String>,
}

pub(super) struct Pick {
    pub(super) sources: Vec<Source>,
    /// The device types the user left allowed.
    pub(super) devices: u32,
    pub(super) clipboard: bool,
    pub(super) remember: bool,
}

/// The device types a remote-desktop dialog can ask about, with their labels.
const DEVICE_ROWS: [(u32, &str, &str); 2] = [
    (
        KEYBOARD,
        "remote_desktop.keyboard",
        "remote_desktop.keyboard_detail",
    ),
    (
        POINTER,
        "remote_desktop.pointer",
        "remote_desktop.pointer_detail",
    ),
];

/// A row of the remote-desktop dialog: a checkbox for something the app may be allowed,
/// with a line on what it lets the app do. `index` tells the rows apart.
fn consent_row(index: usize, allowed: bool, label: &str, detail: &str, t: &Theme) -> Stateful<Div> {
    div()
        .id(("device", index))
        .flex()
        .items_center()
        .gap_2()
        .cursor_pointer()
        .child(widgets::checkbox(("device-box", index), allowed, t))
        .child(
            // Bounded so a long detail (the clipboard's, in Italian) wraps inside the dialog.
            div()
                .flex_1()
                .min_w_0()
                .flex()
                .flex_col()
                .child(
                    div()
                        .text_sm()
                        .text_color(t.fg)
                        .child(rust_i18n::t!(label).into_owned()),
                )
                .child(
                    div()
                        .map(widgets::small)
                        .text_color(t.muted)
                        .child(rust_i18n::t!(detail).into_owned()),
                ),
        )
}

#[derive(Clone, Copy, PartialEq)]
enum Tab {
    Screens,
    Windows,
}

impl Tab {
    fn of(source: &Source) -> Tab {
        match source {
            Source::Window(_) => Tab::Windows,
            _ => Tab::Screens,
        }
    }

    fn label(self) -> String {
        match self {
            Tab::Screens => rust_i18n::t!("screencast.screens"),
            Tab::Windows => rust_i18n::t!("screencast.windows"),
        }
        .into_owned()
    }

    fn id(self) -> &'static str {
        match self {
            Tab::Screens => "tab-screens",
            Tab::Windows => "tab-windows",
        }
    }
}

pub(super) struct Picker {
    focus: FocusHandle,
    items: Vec<Item>,
    tabs: Vec<Tab>,
    tab: Tab,
    multiple: bool,
    /// Whether sources are being asked about, or only device permission.
    sources: bool,
    /// The device types asked for, and whether each is still allowed.
    devices: Vec<(u32, bool)>,
    /// Whether the clipboard is asked about, and if so whether it is still allowed.
    clipboard: Option<bool>,
    can_remember: bool,
    remember: bool,
    requester: Option<String>,
    /// Indices into `items`, in the order they were picked.
    selected: Vec<usize>,
    /// Item the keyboard is on.
    cursor: Option<usize>,
    scroll: ScrollHandle,
    reply: Reply<Pick>,
}

impl Picker {
    pub(super) fn new(
        spec: Spec,
        reply: Reply<Pick>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let focus = cx.focus_handle();
        window.focus(&focus, cx);
        let mut tabs = Vec::new();
        if spec.types & (MONITOR | VIRTUAL) != 0 {
            tabs.push(Tab::Screens);
        }
        if spec.types & WINDOW != 0 {
            tabs.push(Tab::Windows);
        }
        let tab = tabs.first().copied().unwrap_or(Tab::Screens);
        Self {
            focus,
            items: spec.items,
            tabs,
            tab,
            multiple: spec.multiple,
            sources: spec.types != 0,
            devices: DEVICE_ROWS
                .iter()
                .filter(|(device, ..)| spec.devices & device != 0)
                .map(|(device, ..)| (*device, true))
                .collect(),
            clipboard: spec.clipboard.then_some(true),
            can_remember: spec.can_remember,
            remember: true,
            requester: spec.requester,
            selected: Vec::new(),
            cursor: None,
            scroll: ScrollHandle::new(),
            reply,
        }
    }

    /// Items of the current tab.
    fn visible(&self) -> Vec<usize> {
        (0..self.items.len())
            .filter(|&i| Tab::of(&self.items[i].source) == self.tab)
            .collect()
    }

    fn set_tab(&mut self, tab: Tab, cx: &mut Context<Self>) {
        if tab == self.tab {
            return;
        }
        self.tab = tab;
        self.cursor = None;
        if !self.multiple {
            self.selected.clear();
        }
        cx.notify();
    }

    fn toggle(&mut self, index: usize) {
        self.cursor = Some(index);
        match self.selected.iter().position(|&i| i == index) {
            Some(at) if self.multiple => {
                self.selected.remove(at);
            }
            Some(_) => {}
            None if self.multiple => self.selected.push(index),
            None => self.selected = vec![index],
        }
    }

    fn step(&mut self, delta: isize, cx: &mut Context<Self>) {
        let visible = self.visible();
        if visible.is_empty() {
            return;
        }
        let current = self
            .cursor
            .and_then(|c| visible.iter().position(|&i| i == c));
        let next = match current {
            Some(at) => (at as isize + delta).clamp(0, visible.len() as isize - 1) as usize,
            None => 0,
        };
        self.cursor = Some(visible[next]);
        if !self.multiple {
            self.selected = vec![visible[next]];
        }
        self.scroll.scroll_to_item(next);
        cx.notify();
    }

    /// Something is chosen for every part the dialog asks about: a source, if it asks for
    /// one, and at least one device, if it asks for any.
    fn can_confirm(&self) -> bool {
        (!self.sources || !self.selected.is_empty())
            && (self.devices.is_empty() || self.devices.iter().any(|(_, allowed)| *allowed))
    }

    fn confirm(&mut self, window: &mut Window) {
        if !self.can_confirm() {
            return;
        }
        let sources = self
            .selected
            .iter()
            .map(|&i| self.items[i].source.clone())
            .collect();
        let devices = self
            .devices
            .iter()
            .filter(|(_, allowed)| *allowed)
            .fold(0, |mask, (device, _)| mask | device);
        let remember = self.can_remember && self.remember;
        self.reply.send(
            Pick {
                sources,
                devices,
                clipboard: self.clipboard.unwrap_or(false),
                remember,
            },
            window,
        );
    }

    fn subtitle(&self, types: u32) -> SharedString {
        if !self.devices.is_empty() {
            return match (self.requester.as_deref(), self.sources) {
                (Some(app), true) => rust_i18n::t!("remote_desktop.subtitle_app_screen", app = app),
                (Some(app), false) => rust_i18n::t!("remote_desktop.subtitle_app", app = app),
                (None, true) => rust_i18n::t!("remote_desktop.subtitle_screen"),
                (None, false) => rust_i18n::t!("remote_desktop.subtitle"),
            }
            .into_owned()
            .into();
        }
        let screen = types & (MONITOR | VIRTUAL) != 0;
        let window = types & WINDOW != 0;
        match (self.requester.as_deref(), screen, window) {
            (Some(app), true, true) => rust_i18n::t!("screencast.subtitle_app_both", app = app),
            (Some(app), false, true) => rust_i18n::t!("screencast.subtitle_app_window", app = app),
            (Some(app), _, _) => rust_i18n::t!("screencast.subtitle_app_screen", app = app),
            (None, true, true) => rust_i18n::t!("screencast.subtitle_both"),
            (None, false, true) => rust_i18n::t!("screencast.subtitle_window"),
            (None, _, _) => rust_i18n::t!("screencast.subtitle_screen"),
        }
        .into_owned()
        .into()
    }
}

impl Render for Picker {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = Theme::get(cx);
        let visible = self.visible();
        let types = self
            .items
            .iter()
            .fold(0, |types, item| types | item.source.kind());
        let can_share = self.can_confirm();
        let controls = !self.devices.is_empty();

        let clipboard = self.clipboard.map(|allowed| {
            consent_row(
                self.devices.len(),
                allowed,
                "remote_desktop.clipboard",
                "remote_desktop.clipboard_detail",
                &t,
            )
            .on_click(cx.listener(|this, _, _, cx| {
                this.clipboard = this.clipboard.map(|allowed| !allowed);
                cx.notify();
            }))
        });
        let devices = div()
            .flex()
            .flex_col()
            .flex_none()
            .gap_2()
            .children(
                self.devices
                    .iter()
                    .enumerate()
                    .map(|(index, (device, allowed))| {
                        let &(_, label, detail) = DEVICE_ROWS
                            .iter()
                            .find(|(kind, ..)| kind == device)
                            .expect("every device has a row");
                        consent_row(index, *allowed, label, detail, &t).on_click(cx.listener(
                            move |this, _, _, cx| {
                                this.devices[index].1 = !this.devices[index].1;
                                cx.notify();
                            },
                        ))
                    }),
            )
            .children(clipboard);

        let tabs = div()
            .flex()
            .flex_none()
            .gap_1()
            .p_1()
            .rounded_md()
            .bg(t.surface)
            .border_1()
            .border_color(t.border)
            .children(self.tabs.iter().map(|&tab| {
                let active = tab == self.tab;
                div()
                    .id(tab.id())
                    .flex_1()
                    .flex()
                    .justify_center()
                    .py_1()
                    .rounded(px(6.0))
                    .text_sm()
                    .cursor_pointer()
                    .when(active, |d| d.bg(t.selection_bg).text_color(t.selection_fg))
                    .when(!active, |d| d.text_color(t.muted))
                    .child(tab.label())
                    .on_click(cx.listener(move |this, _, _, cx| this.set_tab(tab, cx)))
            }));

        let rows = div()
            .id("sources")
            .flex()
            .flex_col()
            .gap_1()
            .px_1()
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .track_scroll(&self.scroll)
            .children(visible.iter().map(|&index| {
                let item = &self.items[index];
                let selected = self.selected.contains(&index);
                let mut row = widgets::row(("source", index), selected, &t)
                    .border_1()
                    .border_color(gpui::transparent_black());
                if !selected && self.cursor == Some(index) {
                    row = row.border_color(t.muted);
                }
                let icon = match &item.source {
                    Source::Monitor(_) => {
                        widgets::icon("screencast-monitor", 24.0, widgets::row_fg(selected, &t))
                            .into_any_element()
                    }
                    Source::Virtual => {
                        widgets::icon("screencast-virtual", 24.0, widgets::row_fg(selected, &t))
                            .into_any_element()
                    }
                    Source::Window(_) => {
                        widgets::app_icon(item.icon.clone(), &item.app_name, 32.0, &t)
                    }
                };
                row.when(self.multiple, |row| {
                    row.child(widgets::checkbox(("pick", index), selected, &t))
                })
                .child(icon)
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
                        .children(item.detail.clone().map(|d| {
                            div()
                                .map(widgets::small)
                                .text_color(widgets::row_muted(selected, &t))
                                .truncate()
                                .child(d)
                        })),
                )
                .on_click(cx.listener(
                    move |this, event: &gpui::ClickEvent, window, cx| {
                        this.toggle(index);
                        if !this.multiple && event.click_count() >= 2 {
                            this.confirm(window);
                        }
                        cx.notify();
                    },
                ))
            }))
            .when(visible.is_empty(), |list| {
                list.child(
                    div()
                        .flex()
                        .flex_1()
                        .items_center()
                        .justify_center()
                        .child(widgets::note(
                            match self.tab {
                                Tab::Screens => rust_i18n::t!("screencast.no_screen"),
                                Tab::Windows => rust_i18n::t!("screencast.no_window"),
                            }
                            .into_owned(),
                            &t,
                        )),
                )
            });
        let list = widgets::list_box(&t)
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .child(rows);

        let remember = div()
            .id("remember")
            .flex()
            .items_center()
            .gap_2()
            .cursor_pointer()
            .child(widgets::checkbox("remember-box", self.remember, &t))
            .child(
                div().text_sm().text_color(t.fg_2).child(
                    if controls {
                        rust_i18n::t!("remote_desktop.remember")
                    } else {
                        rust_i18n::t!("screencast.remember")
                    }
                    .into_owned(),
                ),
            )
            .on_click(cx.listener(|this, _, _, cx| {
                this.remember = !this.remember;
                cx.notify();
            }));

        dialog::root(&self.focus, &t)
            .key_context(KEY_CONTEXT)
            .on_action(cx.listener(|this, _: &Cancel, window, _| this.reply.cancel(window)))
            .on_action(cx.listener(|this, _: &Confirm, window, _| this.confirm(window)))
            .on_action(cx.listener(|this, _: &SelectPrevious, _, cx| this.step(-1, cx)))
            .on_action(cx.listener(|this, _: &SelectNext, _, cx| this.step(1, cx)))
            .on_action(cx.listener(|this, _: &Toggle, _, cx| {
                if this.multiple
                    && let Some(index) = this.cursor
                {
                    this.toggle(index);
                    cx.notify();
                }
            }))
            .child(dialog::header(
                Some(widgets::icon("screencast-monitor", 28.0, t.accent).into_any_element()),
                if controls {
                    rust_i18n::t!("remote_desktop.title")
                } else {
                    rust_i18n::t!("screencast.title")
                }
                .into_owned(),
                Some(self.subtitle(types)),
                &t,
            ))
            .child(
                dialog::body()
                    .when(controls, |body| body.child(devices))
                    .when(self.sources, |body| {
                        body.when(self.tabs.len() > 1, |body| body.child(tabs))
                            .child(list)
                    }),
            )
            .child(
                dialog::footer(&t)
                    .when(self.can_remember, |f| {
                        f.child(div().flex_1().child(remember))
                    })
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
                            "share",
                            if controls {
                                rust_i18n::t!("remote_desktop.allow")
                            } else {
                                rust_i18n::t!("screencast.share")
                            }
                            .into_owned(),
                            Kind::Primary,
                            !can_share,
                            &t,
                        )
                        .when(can_share, |b| {
                            b.on_click(cx.listener(|this, _, window, _| this.confirm(window)))
                        }),
                    ),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::portals::screencast::WindowId;

    fn monitor(connector: &str, name: &str) -> Monitor {
        Monitor {
            connector: connector.into(),
            key: connector.into(),
            name: name.into(),
            detail: format!("{connector} · 1920×1080"),
        }
    }

    fn window(identifier: &str, app_id: &str, title: &str) -> Toplevel {
        Toplevel {
            id: WindowId::Foreign(identifier.into()),
            app_id: app_id.into(),
            title: title.into(),
        }
    }

    #[test]
    fn the_inventory_becomes_monitor_rows_then_window_rows() {
        let monitors = [monitor("DP-1", "Dell U2720Q"), monitor("DP-2", "LG")];
        let windows = [window("a", "no-such-app-for-this-test", "build log")];
        let rows = items(&monitors, &windows, MONITOR | WINDOW);
        let shown: Vec<(&str, Option<&str>)> = rows
            .iter()
            .map(|r| (r.title.as_str(), r.detail.as_deref()))
            .collect();
        assert_eq!(
            shown,
            [
                ("Dell U2720Q", Some("DP-1 · 1920×1080")),
                ("LG", Some("DP-2 · 1920×1080")),
                ("build log", Some("no-such-app-for-this-test")),
            ]
        );
        assert_eq!(rows[0].source, Source::Monitor(monitors[0].clone()));
        assert_eq!(rows[2].source, Source::Window(windows[0].clone()));
    }

    #[test]
    fn rows_follow_the_source_types_the_request_allows() {
        let monitors = [monitor("DP-1", "Dell")];
        let windows = [window("a", "no-such-app-for-this-test", "t")];
        assert_eq!(items(&monitors, &windows, MONITOR).len(), 1);
        assert_eq!(items(&monitors, &windows, WINDOW).len(), 1);
        assert!(items(&monitors, &windows, 0).is_empty());
        // Nothing offers a virtual monitor that was not asked for.
        assert!(
            items(&monitors, &windows, MONITOR | WINDOW)
                .iter()
                .all(|r| r.source != Source::Virtual)
        );
    }

    #[test]
    fn a_window_without_a_title_is_listed_by_its_app() {
        let rows = items(&[], &[window("a", "no-such-app-for-this-test", "")], WINDOW);
        assert_eq!(rows[0].title, "no-such-app-for-this-test");
    }
}
