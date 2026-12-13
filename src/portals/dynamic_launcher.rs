//! `org.freedesktop.impl.portal.DynamicLauncher`: lets an app (usually a browser) install a
//! launcher for itself or for a web app.
//!
//! `PrepareInstall` shows the icon and the name the launcher will have, lets the user edit
//! the name, and asks for confirmation. `RequestInstallToken` decides which apps may skip
//! that dialog: the frontend already waves through host apps it cannot identify, and this
//! backend adds the app stores and the GNOME web browser, as GNOME does. Everyone else
//! falls back to `PrepareInstall` and gets the dialog.
//!
//! Icon editing (`editable_icon`) is not offered: the icon is always the one the app sent.

use std::{collections::HashMap, sync::Arc};

use gpui::{
    Context, Entity, FocusHandle, Image, ImageFormat, InteractiveElement, IntoElement, ObjectFit,
    ParentElement, Render, SharedString, StatefulInteractiveElement, Styled, StyledImage, Window,
    div, img, prelude::FluentBuilder, px,
};
use rust_i18n::t;
use zbus::{Connection, OwnedObjectPath, OwnedVariant, Variant};

use crate::{
    bridge::{Ui, unblock},
    desktop,
    dialog::{self, Cancel, Reply},
    input::{self, InputState},
    request::{self, Results},
    theme::Theme,
    widgets::{self, Kind, Mirrored},
};

/// Launcher type bits of `SupportedLauncherTypes`.
const APPLICATION: u32 = 1;
const WEBAPP: u32 = 2;

/// Apps that may install launchers without a confirmation dialog: the GNOME app store and
/// browser, which install launchers as part of what the user asked them to do.
const TRUSTED: &[&str] = &["org.gnome.Software", "org.gnome.Epiphany"];

/// Epiphany's own web apps (`org.gnome.Epiphany.WebApp_<hash>`) install their own launchers.
const TRUSTED_PREFIXES: &[&str] = &["org.gnome.Epiphany.WebApp_"];

fn is_trusted(app_id: &str) -> bool {
    TRUSTED.contains(&app_id) || TRUSTED_PREFIXES.iter().any(|p| app_id.starts_with(p))
}

pub struct Portal {
    ui: Ui,
}

impl Portal {
    pub fn new(ui: Ui) -> Self {
        Self { ui }
    }
}

fn boolean(options: &HashMap<String, OwnedVariant>, key: &str, default: bool) -> bool {
    options
        .get(key)
        .and_then(|v| bool::try_from(v.try_clone().ok()?).ok())
        .unwrap_or(default)
}

fn string(options: &HashMap<String, OwnedVariant>, key: &str) -> Option<String> {
    options
        .get(key)
        .and_then(|v| String::try_from(v.try_clone().ok()?).ok())
        .filter(|s| !s.is_empty())
}

/// The image of a serialized `GBytesIcon`: `('bytes', <byte array>)`.
fn icon_image(icon: &Variant<'_>) -> Option<Arc<Image>> {
    let Variant::Structure(structure) = icon else {
        return None;
    };
    let [kind, data] = structure.fields() else {
        return None;
    };
    if <&str>::try_from(kind).ok()? != "bytes" {
        return None;
    }
    let data = match data {
        Variant::Variant(inner) => inner.as_ref(),
        other => other,
    };
    let bytes = Vec::<u8>::try_from(data.try_clone().ok()?).ok()?;
    let format = image_format(&bytes)?;
    Some(Arc::new(Image::from_bytes(format, bytes)))
}

/// The format of encoded image `bytes` by their signature.
fn image_format(bytes: &[u8]) -> Option<ImageFormat> {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        return Some(ImageFormat::Png);
    }
    if bytes.starts_with(&[0xff, 0xd8, 0xff]) {
        return Some(ImageFormat::Jpeg);
    }
    let head = &bytes[..bytes.len().min(512)];
    let head = head.strip_prefix(b"\xef\xbb\xbf").unwrap_or(head);
    let head = head.trim_ascii_start();
    (head.starts_with(b"<?xml") || head.starts_with(b"<svg") || head.starts_with(b"<!--"))
        .then_some(ImageFormat::Svg)
}

#[zbus::interface(name = "org.freedesktop.impl.portal.DynamicLauncher")]
impl Portal {
    #[allow(clippy::too_many_arguments)]
    #[zbus(out_args("response", "results"))]
    async fn prepare_install(
        &self,
        #[zbus(connection)] connection: &Connection,
        handle: OwnedObjectPath,
        app_id: String,
        parent_window: String,
        name: String,
        icon_v: OwnedVariant,
        options: HashMap<String, OwnedVariant>,
    ) -> (u32, Results) {
        let launcher_type = options
            .get("launcher_type")
            .and_then(|v| u32::try_from(v.try_clone().ok()?).ok())
            .unwrap_or(APPLICATION);
        let editable_name = boolean(&options, "editable_name", true);
        let target = string(&options, "target");
        let image = icon_image(&icon_v);

        let ui = self.ui.clone();
        let work = async move {
            let requester = if app_id.is_empty() {
                None
            } else {
                let id = app_id.clone();
                Some(unblock(move || desktop::app_info(&id).name).await)
            };
            let spec = Spec {
                name,
                image,
                webapp: launcher_type == WEBAPP,
                target,
                editable_name,
                requester,
            };
            let answer = dialog::show(
                &ui,
                dialog::Options::new(
                    t!("dynamic_launcher.window_title").into_owned(),
                    440.0,
                    360.0,
                )
                .parent(&parent_window),
                move |reply, window, cx| Install::new(spec, reply, window, cx),
            )
            .await;
            let chosen = match dialog::answered(answer) {
                Ok(chosen) => chosen,
                Err(response) => return response,
            };
            let mut results = Results::new();
            results.insert(
                "name".into(),
                Variant::from(chosen).try_into().expect("a string"),
            );
            // The serialized icon travels as a variant inside the variant of the dictionary.
            let Ok(icon) = (*icon_v).try_clone() else {
                return request::failed();
            };
            let icon = Variant::Variant(Box::new(icon));
            results.insert("icon".into(), icon.try_into().expect("a variant"));
            (request::SUCCESS, results)
        };
        request::run(connection, handle, work).await
    }

    async fn request_install_token(
        &self,
        app_id: String,
        _options: HashMap<String, OwnedVariant>,
    ) -> u32 {
        if is_trusted(&app_id) {
            request::SUCCESS
        } else {
            log::debug!("{app_id:?} may not install launchers without asking");
            request::CANCELLED
        }
    }

    #[zbus(property)]
    fn supported_launcher_types(&self) -> u32 {
        APPLICATION | WEBAPP
    }

    #[zbus(property, name = "version")]
    fn version(&self) -> u32 {
        1
    }
}

// The dialog

struct Spec {
    name: String,
    image: Option<Arc<Image>>,
    webapp: bool,
    target: Option<String>,
    editable_name: bool,
    requester: Option<String>,
}

struct Install {
    focus: FocusHandle,
    name: Entity<InputState>,
    fixed_name: String,
    image: Option<Arc<Image>>,
    webapp: bool,
    target: Option<String>,
    editable_name: bool,
    requester: Option<String>,
    reply: Reply<String>,
}

impl Install {
    fn new(spec: Spec, reply: Reply<String>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let name = input::new_state_with(&spec.name, cx);
        let focus = cx.focus_handle();
        if spec.editable_name {
            input::focus(&name, window, cx);
        } else {
            window.focus(&focus, cx);
        }
        Self {
            focus,
            name,
            fixed_name: spec.name,
            image: spec.image,
            webapp: spec.webapp,
            target: spec.target,
            editable_name: spec.editable_name,
            requester: spec.requester,
            reply,
        }
    }

    /// The name the launcher will get; empty when the user cleared the field.
    fn chosen(&self, cx: &gpui::App) -> String {
        if self.editable_name {
            input::text(&self.name, cx).trim().to_string()
        } else {
            self.fixed_name.clone()
        }
    }

    fn confirm(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let name = self.chosen(cx);
        if !name.is_empty() {
            self.reply.send(name, window);
        }
    }
}

impl Render for Install {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = Theme::get(cx);
        let name = self.chosen(cx);
        let can_install = !name.is_empty();

        let icon = match &self.image {
            Some(image) => div()
                .size(px(64.0))
                .flex_none()
                .rounded(px(14.0))
                .overflow_hidden()
                .child(
                    img(image.clone())
                        .size_full()
                        .object_fit(ObjectFit::Contain),
                )
                .into_any_element(),
            None => widgets::app_icon(None, &name, 64.0, &t),
        };
        let title = if self.webapp {
            t!("dynamic_launcher.title_webapp").into_owned()
        } else {
            t!("dynamic_launcher.title").into_owned()
        };
        let subtitle = self
            .requester
            .as_ref()
            .map(|app| SharedString::from(t!("dynamic_launcher.subtitle", app = app).into_owned()));

        let name_field = if self.editable_name {
            widgets::field_frame(input::focus_handle(&self.name, cx).is_focused(window), &t)
                .child(input::field(
                    "launcher-name",
                    &self.name,
                    t!("dynamic_launcher.name").into_owned(),
                    &t,
                ))
                .into_any_element()
        } else {
            div()
                .text_color(t.fg)
                .child(SharedString::from(self.fixed_name.clone()))
                .into_any_element()
        };

        let card = widgets::card(&t)
            .flex()
            .mirrored()
            .items_center()
            .gap_4()
            .p_4()
            .child(icon)
            .child(
                div()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_w_0()
                    .gap_1()
                    .child(widgets::label(t!("dynamic_launcher.name").into_owned(), &t))
                    .child(name_field)
                    .when_some(self.target.clone(), |d, target| {
                        d.child(
                            widgets::small(div())
                                .text_color(t.muted)
                                .truncate()
                                .child(SharedString::from(target)),
                        )
                    }),
            );

        dialog::root(&self.focus, &t)
            .on_action(cx.listener(|this, _: &Cancel, window, _| this.reply.cancel(window)))
            .child(
                // A clamped window must still show the buttons: the content scrolls instead.
                dialog::body()
                    .id("launcher-body")
                    .overflow_y_scroll()
                    .child(dialog::header(None, title, subtitle, &t))
                    .child(card),
            )
            .child(
                dialog::footer(&t)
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
                            "install",
                            t!("dynamic_launcher.install").into_owned(),
                            Kind::Primary,
                            !can_install,
                            &t,
                        )
                        .when(can_install, |b| {
                            b.on_click(cx.listener(|this, _, window, cx| this.confirm(window, cx)))
                        }),
                    ),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn image_formats_are_told_by_signature() {
        assert_eq!(
            image_format(b"\x89PNG\r\n\x1a\n...."),
            Some(ImageFormat::Png)
        );
        assert_eq!(
            image_format(&[0xff, 0xd8, 0xff, 0xe0]),
            Some(ImageFormat::Jpeg)
        );
        assert_eq!(
            image_format(b"\n  <?xml version=\"1.0\"?><svg/>"),
            Some(ImageFormat::Svg)
        );
        assert_eq!(image_format(b"<svg xmlns=\"\"/>"), Some(ImageFormat::Svg));
        assert_eq!(image_format(b"GIF89a"), None);
        assert_eq!(image_format(b""), None);
    }

    #[test]
    fn only_app_stores_and_epiphany_skip_the_dialog() {
        assert!(is_trusted("org.gnome.Software"));
        assert!(is_trusted("org.gnome.Epiphany.WebApp_1234"));
        assert!(!is_trusted("org.gnome.EpiphanyEvil"));
        assert!(!is_trusted("net.imput.helium"));
        assert!(!is_trusted(""));
    }
}
