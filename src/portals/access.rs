//! `org.freedesktop.impl.portal.Access`: the "Allow or deny" question other portals ask
//! (camera, location, background activity, …).
//!
//! The dialog names the app asking, shows the title, subtitle and body the frontend sends,
//! and renders the extra `choices` as checkboxes (a choice without options is a boolean
//! answered `"true"`/`"false"`) or radio groups.
//!
//! Enter denies and Escape denies: a permission prompt can appear while the user is typing,
//! so a stray key press must never grant. Granting takes a click, or Tab to the grant
//! button followed by Enter.

use std::{collections::HashMap, path::PathBuf};

use gpui::{
    Context, FocusHandle, InteractiveElement, IntoElement, KeyBinding, ParentElement, Render, Rgba,
    SharedString, StatefulInteractiveElement, Styled, Window, actions, div, prelude::FluentBuilder,
    px,
};
use rust_i18n::t;
use zbus::{Connection, OwnedObjectPath, OwnedVariant, Variant};

use crate::{
    bridge::{Ui, unblock},
    desktop::{self, AppInfo},
    dialog::{self, Cancel, Confirm, Reply},
    request::{self, Results},
    theme::Theme,
    widgets::{self, Kind},
};

actions!(access, [NextControl, PreviousControl]);

/// Both the shared dialog context (Escape, Enter) and this dialog's own (Tab): setting a
/// key context on an element replaces the one `dialog::root` set, so it names both.
const KEY_CONTEXT: &str = "PortalDialog AccessDialog";

/// Context the Tab bindings apply in.
const TAB_CONTEXT: &str = "AccessDialog";

pub struct Portal {
    ui: Ui,
}

impl Portal {
    pub fn new(ui: Ui) -> Self {
        ui.run(|cx| {
            cx.bind_keys([
                KeyBinding::new("tab", NextControl, Some(TAB_CONTEXT)),
                KeyBinding::new("shift-tab", PreviousControl, Some(TAB_CONTEXT)),
            ])
        });
        Self { ui }
    }
}

/// One serialized choice: ID, label, options as `(id, label)`, initial selection.
type RawChoice = (String, String, Vec<(String, String)>, String);

fn string(options: &HashMap<String, OwnedVariant>, key: &str) -> Option<String> {
    options
        .get(key)
        .and_then(|v| String::try_from(v.try_clone().ok()?).ok())
        .filter(|s| !s.is_empty())
}

fn raw_choices(options: &HashMap<String, OwnedVariant>) -> Vec<RawChoice> {
    options
        .get("choices")
        .and_then(|v| Vec::<RawChoice>::try_from(v.try_clone().ok()?).ok())
        .unwrap_or_default()
}

#[zbus::interface(name = "org.freedesktop.impl.portal.Access")]
impl Portal {
    #[allow(clippy::too_many_arguments)]
    #[zbus(out_args("response", "results"))]
    async fn access_dialog(
        &self,
        #[zbus(connection)] connection: &Connection,
        handle: OwnedObjectPath,
        app_id: String,
        parent_window: String,
        title: String,
        subtitle: String,
        body: String,
        options: HashMap<String, OwnedVariant>,
    ) -> (u32, Results) {
        let grant =
            string(&options, "grant_label").unwrap_or_else(|| t!("access.allow").into_owned());
        let deny = string(&options, "deny_label").unwrap_or_else(|| t!("access.deny").into_owned());
        let icon = string(&options, "icon");
        let choices = raw_choices(&options);

        let ui = self.ui.clone();
        let work = async move {
            let (requester, icon) = unblock(move || {
                let requester = (!app_id.is_empty()).then(|| desktop::app_info(&app_id));
                let icon = icon.and_then(|name| desktop::icon_path(&name, 48));
                (requester, icon)
            })
            .await;
            let spec = Spec {
                title,
                subtitle,
                body,
                grant,
                deny,
                icon,
                requester,
                choices: choices.into_iter().map(Choice::from).collect(),
            };
            let height = spec.height();
            let answer = dialog::show(
                &ui,
                dialog::Options::new(t!("access.window_title").into_owned(), 460.0, height)
                    .resizable()
                    .parent(&parent_window),
                move |reply, window, cx| AccessDialog::new(spec, reply, window, cx),
            )
            .await;
            let Answer(choices) = match dialog::answered(answer) {
                Ok(answer) => answer,
                Err(response) => return response,
            };
            let mut results = Results::new();
            results.insert(
                "choices".into(),
                Variant::from(choices)
                    .try_into()
                    .expect("an array of string pairs"),
            );
            (request::SUCCESS, results)
        };
        request::run(connection, handle, work).await
    }
}

// The dialog

/// A choice as the dialog tracks it.
struct Choice {
    id: String,
    label: String,
    /// Empty for a boolean choice.
    options: Vec<(String, String)>,
    /// The chosen option ID, or `"true"`/`"false"` for a boolean.
    selected: String,
}

impl From<RawChoice> for Choice {
    fn from((id, label, options, initial): RawChoice) -> Self {
        let selected = if options.is_empty() {
            if initial == "true" { "true" } else { "false" }.to_string()
        } else if options.iter().any(|(option, _)| *option == initial) {
            initial
        } else {
            options[0].0.clone()
        };
        Self {
            id,
            label,
            options,
            selected,
        }
    }
}

struct Spec {
    title: String,
    subtitle: String,
    body: String,
    grant: String,
    deny: String,
    /// Icon of the request itself, shown when no app is asking.
    icon: Option<PathBuf>,
    requester: Option<AppInfo>,
    choices: Vec<Choice>,
}

impl Spec {
    /// A window height that fits the text and the choices without scrolling in the usual case.
    fn height(&self) -> f32 {
        let lines = |text: &str, per_line: usize| -> f32 {
            text.lines()
                .map(|l| l.chars().count().div_ceil(per_line).max(1))
                .sum::<usize>() as f32
        };
        let mut height = 150.0 + 20.0 * lines(&self.body, 56);
        if !self.subtitle.is_empty() {
            height += 20.0 * lines(&self.subtitle, 48);
        }
        if self.requester.is_some() {
            height += 40.0;
        }
        for choice in &self.choices {
            height += if choice.options.is_empty() {
                34.0
            } else {
                28.0 + 32.0 * choice.options.len() as f32
            };
        }
        height.clamp(220.0, 640.0)
    }
}

/// The `(choice id, selected)` pairs sent back on grant.
struct Answer(Vec<(String, String)>);

struct AccessDialog {
    focus: FocusHandle,
    spec: Spec,
    deny_focus: FocusHandle,
    grant_focus: FocusHandle,
    /// One handle per checkbox, or per radio option, in the order they are drawn.
    choice_focus: Vec<Vec<FocusHandle>>,
    reply: Reply<Answer>,
}

impl AccessDialog {
    fn new(spec: Spec, reply: Reply<Answer>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let focus = cx.focus_handle();
        window.focus(&focus, cx);
        let choice_focus = spec
            .choices
            .iter()
            .map(|c| {
                (0..c.options.len().max(1))
                    .map(|_| cx.focus_handle().tab_stop(true))
                    .collect()
            })
            .collect();
        Self {
            focus,
            spec,
            deny_focus: cx.focus_handle().tab_stop(true),
            grant_focus: cx.focus_handle().tab_stop(true),
            choice_focus,
            reply,
        }
    }

    fn grant(&mut self, window: &mut Window) {
        let answer = self
            .spec
            .choices
            .iter()
            .map(|c| (c.id.clone(), c.selected.clone()))
            .collect();
        self.reply.send(Answer(answer), window);
    }

    fn select(&mut self, choice: usize, option: usize, cx: &mut Context<Self>) {
        let Some(c) = self.spec.choices.get_mut(choice) else {
            return;
        };
        match c.options.get(option) {
            Some((id, _)) => c.selected = id.clone(),
            None => {
                c.selected = if c.selected == "true" {
                    "false"
                } else {
                    "true"
                }
                .into()
            }
        }
        cx.notify();
    }

    /// A control that is reached with Tab and shows a ring while it has keyboard focus.
    fn ring(
        &self,
        id: impl Into<gpui::ElementId>,
        handle: &FocusHandle,
        t: &Theme,
    ) -> gpui::Stateful<gpui::Div> {
        let ring = t.accent;
        div()
            .id(id)
            .track_focus(handle)
            .rounded_lg()
            .border_2()
            .border_color(Rgba {
                r: 0.0,
                g: 0.0,
                b: 0.0,
                a: 0.0,
            })
            .focus_visible(move |s| s.border_color(ring))
    }

    fn requester_row(&self, t: &Theme) -> Option<impl IntoElement + use<>> {
        let app = self.spec.requester.as_ref()?;
        Some(
            div()
                .flex()
                .items_center()
                .gap_2()
                .child(widgets::app_icon(app.icon.clone(), &app.name, 24.0, t))
                .child(
                    div()
                        .text_sm()
                        .text_color(t.fg_2)
                        .truncate()
                        .child(SharedString::from(app.name.clone())),
                ),
        )
    }

    fn choice_rows(&self, t: &Theme, cx: &mut Context<Self>) -> Vec<gpui::AnyElement> {
        let mut rows = Vec::new();
        for (ci, choice) in self.spec.choices.iter().enumerate() {
            if choice.options.is_empty() {
                let on = choice.selected == "true";
                let row = self
                    .ring(("choice", ci * 1000), &self.choice_focus[ci][0], t)
                    .flex()
                    .items_center()
                    .gap_2()
                    .px_2()
                    .py_1()
                    .cursor_pointer()
                    .child(widgets::checkbox(("choice-box", ci), on, t))
                    .child(
                        div()
                            .text_sm()
                            .text_color(t.fg_2)
                            .child(choice.label.clone()),
                    )
                    .on_click(cx.listener(move |this, _, _, cx| this.select(ci, 0, cx)))
                    .on_action(cx.listener(move |this, _: &Confirm, _, cx| this.select(ci, 0, cx)));
                rows.push(row.into_any_element());
                continue;
            }
            let group = div()
                .flex()
                .flex_col()
                .gap_1()
                .when(!choice.label.is_empty(), |g| {
                    g.child(div().px_2().child(widgets::label(choice.label.clone(), t)))
                })
                .children(choice.options.iter().enumerate().map(|(oi, (id, label))| {
                    let on = *id == choice.selected;
                    self.ring(
                        ("choice", ci * 1000 + oi + 1),
                        &self.choice_focus[ci][oi],
                        t,
                    )
                    .flex()
                    .items_center()
                    .gap_2()
                    .px_2()
                    .py_1()
                    .cursor_pointer()
                    .child(radio(on, t))
                    .child(div().text_sm().text_color(t.fg_2).child(label.clone()))
                    .on_click(cx.listener(move |this, _, _, cx| this.select(ci, oi, cx)))
                    .on_action(cx.listener(move |this, _: &Confirm, _, cx| this.select(ci, oi, cx)))
                }));
            rows.push(group.into_any_element());
        }
        rows
    }
}

/// A radio button: a ring, with a dot inside when `on`.
fn radio(on: bool, t: &Theme) -> impl IntoElement + use<> {
    div()
        .flex()
        .flex_none()
        .items_center()
        .justify_center()
        .size(px(18.0))
        .rounded_full()
        .border_1()
        .border_color(if on { t.accent } else { t.muted })
        .when(on, |d| {
            d.child(div().size(px(8.0)).rounded_full().bg(t.accent))
        })
}

impl Render for AccessDialog {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = Theme::get(cx);
        let icon = match (&self.spec.requester, &self.spec.icon) {
            (Some(app), _) => widgets::app_icon(app.icon.clone(), &app.name, 44.0, &t),
            (None, Some(path)) => widgets::app_icon(Some(path.clone()), &self.spec.title, 44.0, &t),
            (None, None) => widgets::icon("shield-alert", 36.0, t.accent).into_any_element(),
        };
        let subtitle = (!self.spec.subtitle.is_empty())
            .then(|| SharedString::from(self.spec.subtitle.clone()));
        let rows = self.choice_rows(&t, cx);
        let requester = self.requester_row(&t);

        let content = div()
            .id("access-content")
            .flex()
            .flex_col()
            .gap_3()
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .children(requester)
            .when(!self.spec.body.is_empty(), |d| {
                d.child(
                    div()
                        .text_sm()
                        .text_color(t.fg_2)
                        .child(SharedString::from(self.spec.body.clone())),
                )
            })
            .children(rows);

        let deny = self
            .ring("deny-ring", &self.deny_focus, &t)
            .on_action(cx.listener(|this, _: &Confirm, window, _| this.reply.cancel(window)))
            .child(
                widgets::button("deny", self.spec.deny.clone(), Kind::Secondary, false, &t)
                    .on_click(cx.listener(|this, _, window, _| this.reply.cancel(window))),
            );
        let grant = self
            .ring("grant-ring", &self.grant_focus, &t)
            .on_action(cx.listener(|this, _: &Confirm, window, _| this.grant(window)))
            .child(
                widgets::button("grant", self.spec.grant.clone(), Kind::Primary, false, &t)
                    .on_click(cx.listener(|this, _, window, _| this.grant(window))),
            );

        dialog::root(&self.focus, &t)
            .key_context(KEY_CONTEXT)
            .on_action(cx.listener(|this, _: &Cancel, window, _| this.reply.cancel(window)))
            .on_action(cx.listener(|this, _: &Confirm, window, _| this.reply.cancel(window)))
            .on_action(cx.listener(|_, _: &NextControl, window, cx| window.focus_next(cx)))
            .on_action(cx.listener(|_, _: &PreviousControl, window, cx| window.focus_prev(cx)))
            .child(dialog::header(
                Some(icon),
                self.spec.title.clone(),
                subtitle,
                &t,
            ))
            .child(dialog::body().child(content))
            .child(dialog::footer(&t).child(deny).child(grant))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn raw(options: &[(&str, &str)], initial: &str) -> RawChoice {
        (
            "id".into(),
            "label".into(),
            options
                .iter()
                .map(|(a, b)| (a.to_string(), b.to_string()))
                .collect(),
            initial.into(),
        )
    }

    #[test]
    fn boolean_choice_defaults_to_false() {
        assert_eq!(Choice::from(raw(&[], "")).selected, "false");
        assert_eq!(Choice::from(raw(&[], "true")).selected, "true");
    }

    #[test]
    fn radio_choice_falls_back_to_first_option() {
        let options = [("a", "A"), ("b", "B")];
        assert_eq!(Choice::from(raw(&options, "b")).selected, "b");
        assert_eq!(Choice::from(raw(&options, "")).selected, "a");
        assert_eq!(Choice::from(raw(&options, "zzz")).selected, "a");
    }
}
