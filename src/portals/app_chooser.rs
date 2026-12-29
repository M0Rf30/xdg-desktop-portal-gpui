//! `org.freedesktop.impl.portal.AppChooser`: the "Open with" dialog behind OpenURI.
//!
//! The frontend only asks when it cannot decide itself (no default app, or the user
//! asked to be asked). The dialog lists the candidates it sends, filtered by typing,
//! preselects the last choice, and can make the pick the default for the content type.

use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};

use futures::{StreamExt, channel::mpsc};
use gpui::{
    Context, Entity, FocusHandle, InteractiveElement, IntoElement, KeyBinding, ParentElement,
    Render, ScrollHandle, SharedString, StatefulInteractiveElement, Styled, Subscription, Window,
    actions, div, prelude::FluentBuilder,
};
use rust_i18n::t;
use zbus::{Connection, OwnedObjectPath, OwnedVariant, Variant};

use crate::{
    bridge::{Ui, unblock},
    desktop::{self, AppInfo},
    dialog::{self, Cancel, Confirm, Reply},
    input::{self, InputState, TextChanged},
    request::{self, Results},
    theme::Theme,
    widgets::{self, Kind, Mirrored},
};

actions!(app_chooser, [SelectPrevious, SelectNext]);

const KEY_CONTEXT: &str = "AppChooser";

/// Candidates for each open dialog, by request handle, so `UpdateChoices` can reach it.
type Updates = Arc<Mutex<HashMap<OwnedObjectPath, mpsc::UnboundedSender<Vec<AppInfo>>>>>;

pub struct Portal {
    ui: Ui,
    updates: Updates,
}

impl Portal {
    pub fn new(ui: Ui) -> Self {
        ui.run(|cx| {
            cx.bind_keys([
                KeyBinding::new("up", SelectPrevious, Some(KEY_CONTEXT)),
                KeyBinding::new("down", SelectNext, Some(KEY_CONTEXT)),
            ])
        });
        Self {
            ui,
            updates: Updates::default(),
        }
    }
}

fn string(options: &HashMap<String, OwnedVariant>, key: &str) -> Option<String> {
    options
        .get(key)
        .and_then(|v| String::try_from(v.try_clone().ok()?).ok())
        .filter(|s| !s.is_empty())
}

async fn infos(ids: Vec<String>) -> Vec<AppInfo> {
    unblock(move || ids.iter().map(|id| desktop::app_info(id)).collect()).await
}

#[zbus::interface(name = "org.freedesktop.impl.portal.AppChooser")]
impl Portal {
    #[allow(clippy::too_many_arguments)]
    #[zbus(out_args("response", "results"))]
    async fn choose_application(
        &self,
        #[zbus(connection)] connection: &Connection,
        handle: OwnedObjectPath,
        app_id: String,
        parent_window: String,
        choices: Vec<String>,
        options: HashMap<String, OwnedVariant>,
    ) -> (u32, Results) {
        let last_choice = string(&options, "last_choice");
        let content_type = string(&options, "content_type");
        let file_name = file_name(string(&options, "filename"), string(&options, "uri"));
        let activation_token = string(&options, "activation_token");

        let (tx, rx) = mpsc::unbounded();
        self.updates
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(handle.clone(), tx);

        let ui = self.ui.clone();
        let work = async move {
            let apps = infos(choices).await;
            // Desktop files and shared-mime-info are read from disk: not on the bus thread.
            let shown_type = content_type.clone();
            let (requester, description) = unblock(move || {
                let requester = (!app_id.is_empty()).then(|| desktop::app_info(&app_id).name);
                let description = shown_type.map(|ct| desktop::mime_description(&ct).unwrap_or(ct));
                (requester, description)
            })
            .await;
            let spec = Spec {
                apps,
                last_choice,
                file_name,
                description,
                requester,
                can_remember: content_type.is_some(),
            };
            let picked = dialog::show(
                &ui,
                dialog::Options::new(t!("app_chooser.window_title").into_owned(), 480.0, 560.0)
                    .resizable()
                    .activation()
                    .parent(&parent_window),
                move |reply, window, cx| Chooser::new(spec, rx, reply, window, cx),
            )
            .await;
            let Pick {
                id,
                remember,
                activation_token: issued,
            } = match dialog::answered(picked) {
                Ok(pick) => pick,
                Err(response) => return response,
            };
            if remember && let Some(ct) = content_type {
                let (mime, app) = (ct.clone(), id.clone());
                if let Err(e) = unblock(move || desktop::set_default(&mime, &app)).await {
                    log::warn!("cannot make {id} the default for {ct}: {e}");
                }
            }
            let mut results = Results::new();
            results.insert(
                "choice".into(),
                Variant::from(id).try_into().expect("a string"),
            );
            // The spec asks for a new token after the user's interaction. One issued for the
            // dialog's surface and the user's key press is that; where the compositor cannot
            // issue one, the incoming token is returned, which the spec also allows.
            if let Some(token) = issued.or(activation_token) {
                results.insert(
                    "activation_token".into(),
                    Variant::from(token).try_into().expect("a string"),
                );
            }
            (request::SUCCESS, results)
        };
        let response = request::run(connection, handle.clone(), work).await;
        self.updates
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&handle);
        response
    }

    async fn update_choices(&self, handle: OwnedObjectPath, choices: Vec<String>) {
        let tx = self
            .updates
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&handle)
            .cloned();
        if let Some(tx) = tx {
            let _ = tx.unbounded_send(infos(choices).await);
        }
    }
}

// The dialog

/// The name of the file being opened: `filename` as it is (a plain name, `%` and all), else
/// the decoded last segment of `uri`.
fn file_name(filename: Option<String>, uri: Option<String>) -> Option<String> {
    filename.or_else(|| {
        let uri = uri?;
        let name = uri.rsplit('/').find(|s| !s.is_empty()).unwrap_or(&uri);
        Some(
            percent_encoding::percent_decode_str(name)
                .decode_utf8_lossy()
                .into_owned(),
        )
    })
}

struct Spec {
    apps: Vec<AppInfo>,
    last_choice: Option<String>,
    /// Name of the file being opened.
    file_name: Option<String>,
    /// Content type, described.
    description: Option<String>,
    /// Name of the app asking.
    requester: Option<String>,
    can_remember: bool,
}

struct Pick {
    id: String,
    remember: bool,
    /// A token issued when the user chose, for the app to activate its window with.
    activation_token: Option<String>,
}

struct Chooser {
    focus: FocusHandle,
    search: Entity<InputState>,
    apps: Vec<AppInfo>,
    selected: Option<String>,
    file_name: Option<String>,
    description: Option<String>,
    requester: Option<String>,
    can_remember: bool,
    remember: bool,
    scroll: ScrollHandle,
    reply: Reply<Pick>,
    _subscriptions: Vec<Subscription>,
}

impl Chooser {
    fn new(
        spec: Spec,
        mut updates: mpsc::UnboundedReceiver<Vec<AppInfo>>,
        reply: Reply<Pick>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let search = input::new_state(cx);
        let subscriptions = vec![cx.subscribe(&search, |this, _, _: &TextChanged, cx| {
            this.keep_selection_visible(cx);
            cx.notify();
        })];
        cx.spawn(async move |this, cx| {
            while let Some(apps) = updates.next().await {
                if this
                    .update(cx, |this, cx| {
                        this.apps = apps;
                        this.keep_selection_visible(cx);
                        cx.notify();
                    })
                    .is_err()
                {
                    break;
                }
            }
        })
        .detach();
        input::focus(&search, window, cx);
        let selected = spec
            .last_choice
            .filter(|id| spec.apps.iter().any(|a| &a.id == id))
            .or_else(|| spec.apps.first().map(|a| a.id.clone()));
        Self {
            focus: cx.focus_handle(),
            search,
            apps: spec.apps,
            selected,
            file_name: spec.file_name,
            description: spec.description,
            requester: spec.requester,
            can_remember: spec.can_remember,
            remember: false,
            scroll: ScrollHandle::new(),
            reply,
            _subscriptions: subscriptions,
        }
    }

    fn visible(&self, cx: &gpui::App) -> Vec<&AppInfo> {
        let query = input::text(&self.search, cx).to_lowercase();
        let query = query.trim();
        self.apps
            .iter()
            .filter(|a| {
                query.is_empty()
                    || a.name.to_lowercase().contains(query)
                    || a.id.to_lowercase().contains(query)
            })
            .collect()
    }

    /// Moves the selection to the first visible app when the filter hid it.
    fn keep_selection_visible(&mut self, cx: &gpui::App) {
        let visible = self.visible(cx);
        if !visible
            .iter()
            .any(|a| Some(&a.id) == self.selected.as_ref())
        {
            self.selected = visible.first().map(|a| a.id.clone());
        }
    }

    fn step(&mut self, delta: isize, cx: &mut Context<Self>) {
        let visible = self.visible(cx);
        if visible.is_empty() {
            return;
        }
        let current = visible
            .iter()
            .position(|a| Some(&a.id) == self.selected.as_ref());
        let next = match current {
            Some(i) => (i as isize + delta).clamp(0, visible.len() as isize - 1) as usize,
            None => 0,
        };
        self.selected = Some(visible[next].id.clone());
        self.scroll.scroll_to_item(next);
        cx.notify();
    }

    fn confirm(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(id) = self.selected.clone() else {
            return;
        };
        if !self.visible(cx).iter().any(|a| a.id == id) {
            return;
        }
        let remember = self.remember;
        // Before the window goes: the token is issued for its surface.
        let activation_token = dialog::activation_token(window);
        self.reply.send(
            Pick {
                id,
                remember,
                activation_token,
            },
            window,
        );
    }

    fn title(&self) -> SharedString {
        match &self.file_name {
            Some(name) => t!("app_chooser.title_file", name = name)
                .into_owned()
                .into(),
            None => t!("app_chooser.title").into_owned().into(),
        }
    }

    fn subtitle(&self) -> Option<SharedString> {
        match (&self.description, &self.requester) {
            (Some(d), Some(r)) => Some(
                t!("app_chooser.subtitle_both", description = d, requester = r)
                    .into_owned()
                    .into(),
            ),
            (Some(d), None) => Some(d.clone().into()),
            (None, Some(r)) => Some(
                t!("app_chooser.subtitle_requester", requester = r)
                    .into_owned()
                    .into(),
            ),
            (None, None) => None,
        }
    }
}

impl Render for Chooser {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = Theme::get(cx);
        let visible: Vec<AppInfo> = self.visible(cx).into_iter().cloned().collect();
        let can_open = self
            .selected
            .as_ref()
            .is_some_and(|id| visible.iter().any(|a| &a.id == id));

        let list = widgets::list_box(&t)
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .child(
                div()
                    .id("apps")
                    .flex()
                    .flex_col()
                    .gap_0p5()
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .track_scroll(&self.scroll)
                    .children(visible.iter().enumerate().map(|(i, app)| {
                        let selected = self.selected.as_ref() == Some(&app.id);
                        let id = app.id.clone();
                        widgets::row(("app", i), selected, &t)
                            .child(widgets::app_icon(app.icon.clone(), &app.name, 32.0, &t))
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .min_w_0()
                                    .child(
                                        div()
                                            .text_sm()
                                            .text_color(t.fg)
                                            .truncate()
                                            .child(app.name.clone()),
                                    )
                                    .children(app.comment.clone().map(|c| {
                                        widgets::small(div())
                                            .text_color(t.muted)
                                            .truncate()
                                            .child(c)
                                    })),
                            )
                            .on_click(cx.listener(
                                move |this, event: &gpui::ClickEvent, window, cx| {
                                    this.selected = Some(id.clone());
                                    if event.click_count() >= 2 {
                                        this.confirm(window, cx);
                                    }
                                    cx.notify();
                                },
                            ))
                    }))
                    .when(visible.is_empty(), |list| {
                        list.child(div().flex().flex_1().items_center().justify_center().child(
                            widgets::note(
                                if self.apps.is_empty() {
                                    t!("app_chooser.none_can_open")
                                } else {
                                    t!("app_chooser.no_match")
                                },
                                &t,
                            ),
                        ))
                    }),
            );

        let search_focused = input::focus_handle(&self.search, cx).is_focused(window);
        let search = widgets::field_frame(search_focused, &t)
            .child(widgets::icon_dir("search", 14.0, t.muted))
            .child(input::field(
                "app-search",
                &self.search,
                t!("app_chooser.search").into_owned(),
                &t,
            ));

        let remember = div()
            .id("remember")
            .flex()
            .mirrored()
            .items_center()
            .gap_2()
            .cursor_pointer()
            .child(widgets::checkbox("remember-box", self.remember, &t))
            .child(
                div()
                    .text_sm()
                    .text_color(t.fg)
                    .child(t!("app_chooser.remember").into_owned()),
            )
            .on_click(cx.listener(|this, _, _, cx| {
                this.remember = !this.remember;
                cx.notify();
            }));

        dialog::root(&self.focus, &t)
            // One context string: a second key_context() call replaces root's.
            .key_context("PortalDialog AppChooser")
            .on_action(cx.listener(|this, _: &Cancel, window, _| this.reply.cancel(window)))
            .on_action(cx.listener(|this, _: &Confirm, window, cx| this.confirm(window, cx)))
            .on_action(cx.listener(|this, _: &SelectPrevious, _, cx| this.step(-1, cx)))
            .on_action(cx.listener(|this, _: &SelectNext, _, cx| this.step(1, cx)))
            .child(dialog::header(None, self.title(), self.subtitle(), &t))
            .child(dialog::body().child(search).child(list))
            .child(
                dialog::footer(&t)
                    .when(self.can_remember, |f| {
                        f.child(div().flex_1().child(remember))
                    })
                    .child(
                        widgets::button(
                            "cancel",
                            t!("common.cancel").into_owned(),
                            Kind::Secondary,
                            false,
                            &t,
                        )
                        .on_click(cx.listener(|this, _, window, _| this.reply.cancel(window))),
                    )
                    .child(
                        widgets::button(
                            "open",
                            t!("app_chooser.open").into_owned(),
                            Kind::Primary,
                            !can_open,
                            &t,
                        )
                        .when(can_open, |b| {
                            b.on_click(cx.listener(|this, _, window, cx| this.confirm(window, cx)))
                        }),
                    ),
            )
    }
}

#[cfg(test)]
mod tests {
    use rust_i18n::t;

    use super::file_name;

    #[test]
    fn only_a_uri_is_percent_decoded() {
        let some = |s: &str| Some(s.to_owned());
        assert_eq!(
            file_name(some("report%20final.pdf"), some("file:///tmp/other")),
            some("report%20final.pdf")
        );
        assert_eq!(
            file_name(None, some("file:///tmp/report%20final.pdf")),
            some("report final.pdf")
        );
        assert_eq!(file_name(None, None), None);
    }

    #[test]
    fn catalogs_merge_per_module_files_and_fall_back_to_english() {
        assert_eq!(t!("app_chooser.open", locale = "it"), "Apri");
        assert_eq!(t!("common.cancel", locale = "it"), "Annulla");
        assert_eq!(
            t!("app_chooser.title_file", locale = "it", name = "a.txt"),
            "Apri “a.txt” con"
        );
        assert_eq!(t!("app_chooser.open", locale = "xx"), "Open");
    }
}
