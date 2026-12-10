//! `org.freedesktop.impl.portal.Account`: lets an app ask who the user is.
//!
//! The dialog shows what would be shared (picture, real name, username) and why the app
//! asks. The real name is editable, and the picture can be left out. The picture is the
//! one AccountsService has for the user, else `~/.face` / `~/.face.icon`.

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
};

use gpui::{
    Context, Entity, FocusHandle, InteractiveElement, IntoElement, ParentElement, Render,
    SharedString, StatefulInteractiveElement, Styled, Window, div, prelude::FluentBuilder,
};
use nix::unistd::{Uid, User};
use rust_i18n::t;
use zbus::{Connection, OwnedObjectPath, OwnedVariant, Proxy, Variant};

use crate::{
    bridge::{Ui, unblock},
    desktop,
    dialog::{self, Cancel, Confirm, Reply},
    input::{self, InputState},
    request::{self, Response, Results},
    theme::Theme,
    widgets::{self, Kind},
};

pub struct Portal {
    ui: Ui,
}

impl Portal {
    pub fn new(ui: Ui) -> Self {
        Self { ui }
    }
}

/// Who the user is, as far as the system knows.
#[derive(Clone, Debug)]
struct Identity {
    username: String,
    real_name: String,
    picture: Option<PathBuf>,
}

/// The first field of a GECOS entry (`Full Name,Room,Phone`), which is the real name.
fn gecos_name(gecos: &str) -> Option<&str> {
    gecos
        .split(',')
        .next()
        .map(str::trim)
        .filter(|name| !name.is_empty())
}

/// Real name and picture AccountsService has for `uid`; each `None` when it has nothing.
async fn accounts_service(uid: u32) -> zbus::Result<(Option<String>, Option<PathBuf>)> {
    let system = Connection::system().await?;
    let manager = Proxy::new(
        &system,
        "org.freedesktop.Accounts",
        "/org/freedesktop/Accounts",
        "org.freedesktop.Accounts",
    )
    .await?;
    let user: OwnedObjectPath = manager.call("FindUserById", &(i64::from(uid),)).await?;
    let user = Proxy::new(
        &system,
        "org.freedesktop.Accounts",
        user,
        "org.freedesktop.Accounts.User",
    )
    .await?;
    let real_name = user
        .get_property::<String>("RealName")
        .await
        .ok()
        .filter(|n| !n.trim().is_empty());
    let icon = user
        .get_property::<String>("IconFile")
        .await
        .ok()
        .map(PathBuf::from)
        .filter(|p| p.is_file());
    Ok((real_name, icon))
}

/// The user's own picture files, in the order the desktop prefers them.
fn face_files(home: &Path) -> [PathBuf; 2] {
    [home.join(".face"), home.join(".face.icon")]
}

async fn identity() -> Option<Identity> {
    let uid = Uid::current();
    let user = unblock(move || User::from_uid(uid)).await.ok().flatten()?;
    let (service_name, service_icon) = accounts_service(uid.as_raw())
        .await
        .map_err(|e| log::debug!("AccountsService has nothing for {}: {e}", user.name))
        .unwrap_or_default();
    let gecos = user.gecos.to_string_lossy().into_owned();
    let real_name = service_name
        .or_else(|| gecos_name(&gecos).map(str::to_string))
        .unwrap_or_else(|| user.name.clone());
    let picture = service_icon.or_else(|| face_files(&user.dir).into_iter().find(|p| p.is_file()));
    Some(Identity {
        username: user.name,
        real_name,
        picture,
    })
}

fn string(options: &HashMap<String, OwnedVariant>, key: &str) -> Option<String> {
    options
        .get(key)
        .and_then(|v| String::try_from(v.try_clone().ok()?).ok())
        .filter(|s| !s.is_empty())
}

/// `file://` URI of an absolute path.
pub(super) fn file_uri(path: &Path) -> String {
    use percent_encoding::{AsciiSet, CONTROLS, utf8_percent_encode};
    const PATH: &AsciiSet = &CONTROLS
        .add(b' ')
        .add(b'"')
        .add(b'#')
        .add(b'%')
        .add(b'<')
        .add(b'>')
        .add(b'?')
        .add(b'`')
        .add(b'{')
        .add(b'}');
    format!(
        "file://{}",
        utf8_percent_encode(&path.to_string_lossy(), PATH)
    )
}

#[zbus::interface(name = "org.freedesktop.impl.portal.Account")]
impl Portal {
    async fn get_user_information(
        &self,
        #[zbus(connection)] connection: &Connection,
        handle: OwnedObjectPath,
        app_id: String,
        _window: String,
        options: HashMap<String, OwnedVariant>,
    ) -> Response {
        let reason = string(&options, "reason");
        let ui = self.ui.clone();
        let work = async move {
            let Some(identity) = identity().await else {
                log::warn!("cannot look up the current user");
                return request::failed();
            };
            let requester = if app_id.is_empty() {
                None
            } else {
                let id = app_id.clone();
                Some(unblock(move || desktop::app_info(&id).name).await)
            };
            let username = identity.username.clone();
            let spec = Spec {
                identity,
                requester,
                reason,
            };
            let answer = dialog::show(
                &ui,
                dialog::Options::new(t!("account.window_title").into_owned(), 440.0, 400.0),
                move |reply, window, cx| Share::new(spec, reply, window, cx),
            )
            .await;
            let Some(Shared { name, picture }) = answer else {
                return request::cancelled();
            };
            let mut results = Results::new();
            let mut put = |key: &str, value: String| {
                results.insert(
                    key.into(),
                    Variant::from(value).try_into().expect("a string"),
                );
            };
            put("id", username.clone());
            put("name", if name.is_empty() { username } else { name });
            if let Some(picture) = picture {
                put("image", file_uri(&picture));
            }
            (request::SUCCESS, results)
        };
        request::run(connection, handle, work).await
    }
}

// The dialog

struct Spec {
    identity: Identity,
    requester: Option<String>,
    reason: Option<String>,
}

/// What the user agreed to share.
struct Shared {
    name: String,
    picture: Option<PathBuf>,
}

struct Share {
    focus: FocusHandle,
    name: Entity<InputState>,
    identity: Identity,
    requester: Option<String>,
    reason: Option<String>,
    share_picture: bool,
    reply: Reply<Shared>,
}

impl Share {
    fn new(spec: Spec, reply: Reply<Shared>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let name = input::new_state_with(&spec.identity.real_name, cx);
        input::focus(&name, window, cx);
        Self {
            focus: cx.focus_handle(),
            name,
            identity: spec.identity,
            requester: spec.requester,
            reason: spec.reason,
            share_picture: true,
            reply,
        }
    }

    fn confirm(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let name = input::text(&self.name, cx).trim().to_string();
        let picture = self.identity.picture.clone().filter(|_| self.share_picture);
        self.reply.send(Shared { name, picture }, window);
    }
}

impl Render for Share {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = Theme::get(cx);
        let typed = input::text(&self.name, cx);
        let shown_name = if typed.trim().is_empty() {
            self.identity.username.clone()
        } else {
            typed
        };
        let title = match &self.requester {
            Some(app) => t!("account.title_app", app = app).into_owned(),
            None => t!("account.title").into_owned(),
        };
        let has_picture = self.identity.picture.is_some();

        let card = div()
            .flex()
            .flex_col()
            .items_center()
            .gap_3()
            .p_4()
            .rounded_lg()
            .bg(t.surface)
            .border_1()
            .border_color(t.border)
            .child(widgets::avatar(
                self.identity.picture.clone().filter(|_| self.share_picture),
                &shown_name,
                72.0,
                &t,
            ))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .w_full()
                    .gap_1()
                    .child(widgets::label(t!("account.name").into_owned(), &t))
                    .child(
                        widgets::field_frame(
                            input::focus_handle(&self.name, cx).is_focused(window),
                            &t,
                        )
                        .child(input::field(
                            "account-name",
                            &self.name,
                            t!("account.name_placeholder").into_owned(),
                            &t,
                        )),
                    ),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .w_full()
                    .gap_1()
                    .child(widgets::label(t!("account.username").into_owned(), &t))
                    .child(
                        div()
                            .text_sm()
                            .text_color(t.fg_2)
                            .child(SharedString::from(self.identity.username.clone())),
                    ),
            );

        let picture_toggle = div()
            .id("share-picture")
            .flex()
            .items_center()
            .gap_2()
            .cursor_pointer()
            .child(widgets::checkbox(
                "share-picture-box",
                self.share_picture,
                &t,
            ))
            .child(
                div()
                    .text_sm()
                    .text_color(t.fg_2)
                    .child(t!("account.share_picture").into_owned()),
            )
            .on_click(cx.listener(|this, _, _, cx| {
                this.share_picture = !this.share_picture;
                cx.notify();
            }));

        dialog::root(&self.focus, &t)
            .on_action(cx.listener(|this, _: &Cancel, window, _| this.reply.cancel(window)))
            .on_action(cx.listener(|this, _: &Confirm, window, cx| this.confirm(window, cx)))
            .child(dialog::header(
                None,
                title,
                self.reason.clone().map(SharedString::from),
                &t,
            ))
            .child(dialog::body().child(card))
            .child(
                dialog::footer(&t)
                    .when(has_picture, |f| {
                        f.child(div().flex_1().child(picture_toggle))
                    })
                    .child(
                        widgets::button(
                            "cancel",
                            t!("account.dont_share").into_owned(),
                            Kind::Secondary,
                            false,
                            &t,
                        )
                        .on_click(cx.listener(|this, _, window, _| this.reply.cancel(window))),
                    )
                    .child(
                        widgets::button(
                            "share",
                            t!("account.share").into_owned(),
                            Kind::Primary,
                            false,
                            &t,
                        )
                        .on_click(cx.listener(|this, _, window, cx| this.confirm(window, cx))),
                    ),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gecos_name_is_the_first_field() {
        assert_eq!(gecos_name("Ada Lovelace,Room 1,555,"), Some("Ada Lovelace"));
        assert_eq!(gecos_name("Ada Lovelace"), Some("Ada Lovelace"));
        assert_eq!(gecos_name(",Room 1"), None);
        assert_eq!(gecos_name(""), None);
    }

    #[test]
    fn file_uri_escapes_what_a_uri_cannot_carry() {
        assert_eq!(
            file_uri(Path::new("/home/a b/#1/é.png")),
            "file:///home/a%20b/%231/%C3%A9.png"
        );
    }
}
