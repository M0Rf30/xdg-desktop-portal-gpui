//! The dialog that asks whether an app may capture the keyboard and the pointer.
//!
//! It lists what the app asked for and the portal can do, each with a tick that is set to
//! start with (the app asked, so declining is the deliberate act, as in the remote-desktop
//! dialog); the user may untick one. Allow is disabled when nothing is ticked. Enter allows
//! and Escape cancels.

use gpui::{
    Context, Div, FocusHandle, InteractiveElement, IntoElement, ParentElement, Render, Stateful,
    StatefulInteractiveElement, Styled, Window, div, prelude::FluentBuilder,
};

use crate::{
    bridge::Ui,
    dialog::{self, Cancel, Confirm, Reply, Unavailable},
    theme::Theme,
    widgets::{self, Kind, Mirrored},
};

/// What the dialog is about.
pub struct Ask {
    /// The app's display name, when it has an identity.
    pub app_name: Option<String>,
    /// Whether the app asked for the keyboard, and the portal can capture it.
    pub keyboard: bool,
    /// Likewise for the pointer.
    pub pointer: bool,
}

/// What the user allowed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Grant {
    pub keyboard: bool,
    pub pointer: bool,
}

/// Asks the user. `Ok(None)` when they cancel.
pub async fn ask(ui: &Ui, parent_window: &str, ask: Ask) -> Result<Option<Grant>, Unavailable> {
    let rows = f32::from(u8::from(ask.keyboard) + u8::from(ask.pointer));
    dialog::show(
        ui,
        dialog::Options::new(
            rust_i18n::t!("input_capture.window_title").into_owned(),
            520.0,
            210.0 + 52.0 * rows,
        )
        .parent(parent_window),
        move |reply, window, cx| Consent::new(ask, reply, window, cx),
    )
    .await
}

/// A row of the dialog: a tick for something the app may be allowed, with a line on what it
/// lets the app do. `index` tells the rows apart.
fn consent_row(index: usize, allowed: bool, label: &str, detail: &str, t: &Theme) -> Stateful<Div> {
    widgets::row(("capture", index), false, t)
        .child(widgets::checkbox(("capture-box", index), allowed, t))
        .child(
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

/// The ticks of the dialog: `None` for a row that is not offered, else whether it is ticked.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Choice {
    keyboard: Option<bool>,
    pointer: Option<bool>,
}

impl Choice {
    /// Every offered row ticked.
    fn of(ask: &Ask) -> Self {
        Self {
            keyboard: ask.keyboard.then_some(true),
            pointer: ask.pointer.then_some(true),
        }
    }

    fn grant(self) -> Grant {
        Grant {
            keyboard: self.keyboard == Some(true),
            pointer: self.pointer == Some(true),
        }
    }

    /// Allowing needs something ticked.
    fn can_allow(self) -> bool {
        let grant = self.grant();
        grant.keyboard || grant.pointer
    }
}

struct Consent {
    focus: FocusHandle,
    app_name: Option<String>,
    choice: Choice,
    reply: Reply<Grant>,
}

impl Consent {
    fn new(ask: Ask, reply: Reply<Grant>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let focus = cx.focus_handle();
        window.focus(&focus, cx);
        Self {
            focus,
            choice: Choice::of(&ask),
            app_name: ask.app_name,
            reply,
        }
    }

    fn confirm(&mut self, window: &mut Window) {
        if self.choice.can_allow() {
            let grant = self.choice.grant();
            self.reply.send(grant, window);
        }
    }
}

impl Render for Consent {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = Theme::get(cx);
        let subtitle = match &self.app_name {
            Some(app) => rust_i18n::t!("input_capture.subtitle_app", app = app),
            None => rust_i18n::t!("input_capture.subtitle"),
        }
        .into_owned();
        let can_allow = self.choice.can_allow();
        dialog::root(&self.focus, &t)
            .on_action(cx.listener(|this, _: &Cancel, window, _| this.reply.cancel(window)))
            .on_action(cx.listener(|this, _: &Confirm, window, _| this.confirm(window)))
            .child(dialog::header(
                Some(widgets::icon("shield-alert", 28.0, t.accent).into_any_element()),
                rust_i18n::t!("input_capture.title").into_owned(),
                Some(subtitle.into()),
                &t,
            ))
            .child(
                dialog::body()
                    .when_some(self.choice.keyboard, |body, ticked| {
                        body.child(
                            consent_row(
                                0,
                                ticked,
                                "input_capture.keyboard",
                                "input_capture.keyboard_detail",
                                &t,
                            )
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.choice.keyboard = this.choice.keyboard.map(|on| !on);
                                cx.notify();
                            })),
                        )
                    })
                    .when_some(self.choice.pointer, |body, ticked| {
                        body.child(
                            consent_row(
                                1,
                                ticked,
                                "input_capture.pointer",
                                "input_capture.pointer_detail",
                                &t,
                            )
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.choice.pointer = this.choice.pointer.map(|on| !on);
                                cx.notify();
                            })),
                        )
                    })
                    .child(
                        widgets::callout(&t).child(
                            div()
                                .flex()
                                .mirrored()
                                .items_start()
                                .gap_2()
                                .child(widgets::icon("shield-alert", 14.0, t.warning))
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .text_sm()
                                        .child(rust_i18n::t!("input_capture.warning").into_owned()),
                                ),
                        ),
                    ),
            )
            .child(
                dialog::footer(&t)
                    .child(
                        widgets::button(
                            "deny",
                            rust_i18n::t!("input_capture.deny").into_owned(),
                            Kind::Secondary,
                            false,
                            &t,
                        )
                        .on_click(cx.listener(|this, _, window, _| this.reply.cancel(window))),
                    )
                    .child(
                        widgets::button(
                            "allow",
                            rust_i18n::t!("input_capture.allow").into_owned(),
                            Kind::Primary,
                            !can_allow,
                            &t,
                        )
                        .when(can_allow, |b| {
                            b.on_click(cx.listener(|this, _, window, _| this.confirm(window)))
                        }),
                    ),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ask(keyboard: bool, pointer: bool) -> Ask {
        Ask {
            app_name: None,
            keyboard,
            pointer,
        }
    }

    #[test]
    fn every_offered_row_starts_ticked() {
        let choice = Choice::of(&ask(true, false));
        assert_eq!(choice.keyboard, Some(true));
        assert_eq!(choice.pointer, None);
        assert_eq!(
            Choice::of(&ask(true, true)).grant(),
            Grant {
                keyboard: true,
                pointer: true
            }
        );
    }

    #[test]
    fn a_row_that_is_not_offered_is_never_granted() {
        let grant = Choice::of(&ask(false, true)).grant();
        assert!(!grant.keyboard);
        assert!(grant.pointer);
    }

    #[test]
    fn allowing_needs_something_ticked() {
        let mut choice = Choice::of(&ask(true, true));
        assert!(choice.can_allow());
        choice.keyboard = Some(false);
        assert!(choice.can_allow());
        choice.pointer = Some(false);
        assert!(!choice.can_allow());
    }
}
